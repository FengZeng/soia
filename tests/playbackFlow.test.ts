import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createRenderer, reactive, ref } from "vue";
import ts from "typescript";
import type { PlayerApi } from "../src/composables/usePlaybackController.ts";
import type { PlaylistSourceClient } from "../src/core-client/PlaylistSourceClient.ts";
import type { PlaylistSourceContinuationResultDto } from "../src/core-client/generated/PlaylistSourceContinuationResultDto.ts";
import type { PreparePlaylistSourceOperationResultDto } from "../src/core-client/generated/PreparePlaylistSourceOperationResultDto.ts";

// Execute the real composables and Vue lifecycle. Only the persisted-settings IO is replaced.
const require = createRequire(import.meta.url);
const moduleCache = new Map<string, { exports: unknown }>();
const loadModule = (file: string): unknown => {
  const cached = moduleCache.get(file);
  if (cached) return cached.exports;
  const module = { exports: {} };
  moduleCache.set(file, module);
  const compiled = ts.transpileModule(readFileSync(file, "utf8"), {
    compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.CommonJS },
  });
  const localRequire = (name: string): unknown => {
    if (name === "./useUiStateStore") return { loadUiState: async () => null };
    if (name.startsWith(".")) return loadModule(path.resolve(path.dirname(file), `${name}.ts`));
    return require(name);
  };
  new Function("require", "module", "exports", compiled.outputText)(localRequire, module, module.exports);
  return module.exports;
};
const { usePlaybackFlow } = loadModule(fileURLToPath(
  new URL("../src/composables/usePlaybackFlow.ts", import.meta.url),
)) as typeof import("../src/composables/usePlaybackFlow.ts");
const { usePlaybackLoadingState } = loadModule(fileURLToPath(
  new URL("../src/composables/usePlaybackLoadingState.ts", import.meta.url),
)) as typeof import("../src/composables/usePlaybackLoadingState.ts");
const { useAppPlaybackEvents } = loadModule(fileURLToPath(
  new URL("../src/composables/useAppPlaybackEvents.ts", import.meta.url),
)) as typeof import("../src/composables/useAppPlaybackEvents.ts");

const deferred = <T>() => {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
};
const settle = async () => {
  for (let attempt = 0; attempt < 12; attempt += 1) await Promise.resolve();
};
const result = (key: string): PlaylistSourceContinuationResultDto => ({
  playlistId: null, playbackKey: key, title: null, isLivePlayback: false, superseded: false,
});
const action: PreparePlaylistSourceOperationResultDto = {
  type: "clientActionRequired",
  action: { operationId: "selected-files", suggestedName: "Selected files", itemCount: 2, sourceLabel: null },
  isLivePlayback: false,
  playlistEntryCount: 2,
};
const renderer = createRenderer({
  createElement: () => ({}), createText: () => ({}), createComment: () => ({}),
  insert: () => {}, remove: () => {}, setText: () => {}, setElementText: () => {},
  parentNode: () => null, nextSibling: () => null, patchProp: () => {},
});

const fixture = (options: {
  onPlaybackIntent?: () => Promise<void>;
  confirmation?: ReturnType<typeof deferred<{ shouldCreate: boolean; name: string }>>;
} = {}) => {
  const loads: Array<{ key: string; requestId?: string } & ReturnType<typeof deferred<PlaylistSourceContinuationResultDto>>> = [];
  const preparations: Array<{ sources: string[]; clientId: string } & ReturnType<typeof deferred<PreparePlaylistSourceOperationResultDto>>> = [];
  const continuations: Array<{ clientId: string } & ReturnType<typeof deferred<PlaylistSourceContinuationResultDto>>> = [];
  const started: Array<{ url: string; position: number }> = [];
  let confirmationCount = 0;
  const loading = usePlaybackLoadingState();
  const player = {
    state: reactive({
      media: { url: "", title: "", isFileLoaded: false, isLivePlayback: false, lastLoadedUrl: "" },
      playback: {
        currentTime: 0, duration: 0, bufferedTime: 0, isPlaying: false, isBuffering: false,
        downloadSpeedBps: 0, hwdecCurrent: "", videoBitrate: 0, volume: 100,
      },
      window: { isFullscreen: false },
    }),
    loadPlaybackSource: (key: string, _title?: string, requestId?: string) => {
      const load = { key, requestId, ...deferred<PlaylistSourceContinuationResultDto>() };
      loads.push(load);
      return load.promise;
    },
    stopPlayback: async () => {},
    setLoopFile: async () => {},
  } as unknown as PlayerApi;
  const playlistSourceClient: PlaylistSourceClient = {
    prepare: ({ sources, clientId }) => {
      const prepare = { sources: [...sources], clientId, ...deferred<PreparePlaylistSourceOperationResultDto>() };
      preparations.push(prepare);
      return prepare.promise;
    },
    continue: ({ clientId }) => {
      const continuation = { clientId, ...deferred<PlaylistSourceContinuationResultDto>() };
      continuations.push(continuation);
      return continuation.promise;
    },
  };
  let flow!: ReturnType<typeof usePlaybackFlow>;
  const app = renderer.createApp({ setup: () => {
    flow = usePlaybackFlow({
      isMacOS: false, player, playlistSourceClient, loadingState: loading,
      tracks: { resetTracks: () => {} },
      history: { updateTitle: () => {}, recordStop: async () => {} },
      nowPlaying: { clearArtwork: () => {}, clearNowPlaying: () => {} },
      hideAllMenus: () => {}, isInfoOpen: ref(false), onPlaybackIntent: options.onPlaybackIntent,
      requestPlaylistCreation: async () => {
        confirmationCount += 1;
        return options.confirmation
          ? await options.confirmation.promise
          : { shouldCreate: true, name: "Selected files" };
      },
    });
    return () => null;
  } });
  app.mount({});
  const playbackEvents = useAppPlaybackEvents({
    player,
    tracks: { applyExternalTracksForUrl: async () => {} },
    history: {
      markPlaybackStarted: (url, position) => { started.push({ url, position }); },
      recordProgress: () => {},
    },
    nowPlaying: { updateNowPlayingMetadata: () => {}, captureNowPlayingArtwork: async () => {} },
    pendingResume: flow.pendingResume, isLoopOne: ref(false), loadingState: loading,
  });
  return {
    player, loading, flow, loads, preparations, continuations, started, playbackEvents,
    fileLoaded: () => {
      player.state.media.isFileLoaded = true;
      player.state.media.lastLoadedUrl = player.state.media.url;
      playbackEvents.onFileLoaded();
    },
    get confirmationCount() { return confirmationCount; },
    dispose: () => app.unmount(),
  };
};

const sourceA = "https://media.example/previous.mp4";
const sourceB = "/media/B.mp4";
const sourceC = "/media/C.mp4";

test("old loading, error and prepared events do not cancel a multi-file selection", async () => {
  const f = fixture();
  try {
    const previous = f.flow.playPath(sourceA);
    await settle();
    const selected = f.flow.openSelectedPaths([sourceB, sourceC]);
    await settle();
    assert.equal(f.loading.loadingUrl.value, sourceB);
    f.flow.onSourceLoadState({ loading: true, loadingKey: sourceA, error: null });
    f.flow.onSourceLoadState({ loading: false, loadingKey: sourceA, error: "Old source failed" });
    f.flow.onPlaybackLoadPrepared({ playbackKey: sourceA, resumePosition: 50, requestId: f.loads[0].requestId });
    assert.equal(f.loading.loadingUrl.value, sourceB);
    assert.equal(f.loading.loadError.value, "");
    assert.equal(f.player.state.media.url, sourceB);
    assert.equal(f.flow.pendingResume.value, null);
    f.preparations[0].resolve(action);
    await settle();
    assert.equal(f.confirmationCount, 1);
    assert.equal(f.continuations.length, 1);
    assert.equal(f.continuations[0].clientId, f.preparations[0].clientId);
    f.continuations[0].resolve(result(sourceB));
    await selected;
    f.loads[0].resolve(result(sourceA));
    await previous;
    assert.equal(f.player.state.media.url, sourceB);
  } finally { f.dispose(); }
});

test("a failed multi-file preparation retries the entire selection rather than the previous URL", async () => {
  const f = fixture();
  try {
    const previous = f.flow.playPath(sourceA);
    await settle();
    const sources = [sourceB, sourceC];
    const selected = f.flow.openSelectedPaths(sources);
    await settle();
    sources[0] = "/changed-after-selection.mp4";
    f.preparations[0].reject(new Error("Preparation failed"));
    await selected;
    assert.equal(f.loading.failedUrl.value, sourceB);
    const retry = f.flow.onRetryFailedLoad();
    await settle();
    assert.deepEqual(f.preparations[1].sources, [sourceB, sourceC]);
    assert.notEqual(f.preparations[1].clientId, f.preparations[0].clientId);
    assert.equal(f.loads.length, 1, "Retry must not directly reopen the previous URL");
    f.preparations[1].resolve({ type: "completed", result: result(sourceB), playlistEntryCount: 2 });
    await retry;
    f.loads[0].reject(new Error("Late previous error"));
    await previous;
    assert.equal(f.loading.loadError.value, "");
    assert.equal(f.player.state.media.url, sourceB);
  } finally { f.dispose(); }
});

test("old events stay isolated while saving playback intent and awaiting confirmation", async () => {
  const intent = deferred<void>();
  const confirmation = deferred<{ shouldCreate: boolean; name: string }>();
  let intentCount = 0;
  const f = fixture({
    onPlaybackIntent: () => ++intentCount === 1 ? Promise.resolve() : intent.promise,
    confirmation,
  });
  try {
    const previous = f.flow.playPath(sourceA);
    await settle();
    const selected = f.flow.openSelectedPaths([sourceB, sourceC]);
    f.flow.onSourceLoadState({ loading: false, loadingKey: sourceA, error: "Previous failure" });
    f.flow.onPlaybackLoadPrepared({ playbackKey: sourceA, resumePosition: 60, requestId: f.loads[0].requestId });
    assert.equal(f.loading.loadError.value, "");
    assert.equal(f.flow.pendingResume.value, null);
    intent.resolve();
    await settle();
    f.preparations[0].resolve(action);
    await settle();
    f.flow.onSourceLoadState({ loading: true, loadingKey: sourceA, error: null });
    f.flow.onSourceLoadState({ loading: false, loadingKey: sourceA, error: "Previous failure" });
    assert.equal(f.loading.loadingUrl.value, sourceB);
    confirmation.resolve({ shouldCreate: true, name: "Selected files" });
    await settle();
    assert.equal(f.continuations.length, 1);
    f.continuations[0].resolve(result(sourceB));
    await selected;
    f.loads[0].resolve(result(sourceA));
    await previous;
  } finally { f.dispose(); }
});

test("a superseded confirmation cannot submit playback after a newer request", async () => {
  const confirmation = deferred<{ shouldCreate: boolean; name: string }>();
  const f = fixture({ confirmation });
  try {
    const selected = f.flow.openSelectedPaths([sourceB, sourceC]);
    await settle();
    f.preparations[0].resolve(action);
    await settle();
    const latest = f.flow.playPath(sourceA);
    await settle();
    confirmation.resolve({ shouldCreate: true, name: "Old selection" });
    await selected;
    assert.equal(f.continuations.length, 0);
    f.loads[0].resolve(result(sourceA));
    await latest;
    assert.equal(f.player.state.media.url, sourceA);
  } finally { f.dispose(); }
});

test("prepared canonical network keys and their failures still belong to the active request", async () => {
  const f = fixture();
  const source = "smb://server/share/video.mkv";
  const canonical = "soia://smb/connection/video.mkv";
  try {
    const opening = f.flow.playPath(source);
    await settle();
    f.flow.onSourceLoadState({ loading: true, loadingKey: source, error: null });
    f.flow.onSourceLoadState({ loading: true, loadingKey: canonical, error: null });
    f.flow.onPlaybackLoadPrepared({ playbackKey: canonical, resumePosition: 25, requestId: f.loads[0].requestId });
    assert.equal(f.player.state.media.url, canonical);
    assert.equal(f.loading.loadingUrl.value, canonical);
    assert.deepEqual(f.flow.pendingResume.value, { url: canonical, position: 25 });
    f.flow.onSourceLoadState({ loading: false, loadingKey: canonical, error: "Network file failed" });
    f.loads[0].resolve(result(canonical));
    await opening;
    assert.equal(f.loading.loadError.value, "Network file failed");
    assert.equal(f.loading.failedUrl.value, canonical);
    assert.equal(f.loading.isLoading.value, false);
  } finally { f.dispose(); }
});

test("canonical resolution can return to a previously opened key without accepting its old snapshots", async () => {
  const f = fixture();
  const source = "smb://server/share/video.mkv";
  const canonical = "soia://smb/connection/video.mkv";
  try {
    const previous = f.flow.playPath(canonical);
    await settle();
    const opening = f.flow.playPath(source);
    await settle();
    f.flow.onSourceLoadState({ loading: true, loadingKey: canonical, error: null });
    assert.equal(f.loading.loadingUrl.value, source);
    f.flow.onSourceLoadState({ loading: true, loadingKey: source, error: null });
    f.flow.onSourceLoadState({ loading: true, loadingKey: canonical, error: null });
    f.flow.onPlaybackLoadPrepared({ playbackKey: canonical, resumePosition: 15, requestId: f.loads[1].requestId });
    assert.equal(f.player.state.media.url, canonical);
    assert.equal(f.loading.loadingUrl.value, canonical);
    assert.deepEqual(f.flow.pendingResume.value, { url: canonical, position: 15 });
    f.loads[1].resolve(result(canonical));
    await opening;
    f.loads[0].reject(new Error("Late previous error"));
    await previous;
    assert.equal(f.loading.loadError.value, "");
  } finally { f.dispose(); }
});

test("a single-entry playlist can fail on its previous entry before the RPC completes", async () => {
  const f = fixture();
  try {
    f.player.state.media.url = sourceB;
    f.player.state.media.isFileLoaded = true;
    const opening = f.flow.openSelectedPaths(["/media/single-entry.m3u"]);
    await settle();
    // Core loads the entry directly, so there is no sourceLoading snapshot for the playlist.
    f.flow.onSourceLoadState({ loading: true, loadingKey: sourceB, error: null });
    f.flow.onPlaybackLoadPrepared({
      playbackKey: sourceB, resumePosition: 15, requestId: f.preparations[0].clientId,
    });
    f.flow.onSourceLoadState({ loading: false, loadingKey: sourceB, error: "Current entry failed" });
    f.preparations[0].resolve({ type: "completed", result: result(sourceB), playlistEntryCount: 1 });
    await opening;
    assert.equal(f.loading.loadError.value, "Current entry failed");
    assert.equal(f.loading.isLoading.value, false);
    assert.equal(f.loading.failedUrl.value, sourceB);
    assert.equal(f.player.state.media.url, sourceB);
  } finally { f.dispose(); }
});

test("a fast canonical success records the entry and resume position before the RPC completes", async () => {
  const f = fixture();
  try {
    const previous = f.flow.playPath(sourceB);
    await settle();
    const opening = f.flow.openSelectedPaths(["/media/single-entry.m3u"]);
    await settle();
    f.flow.onPlaybackLoadPrepared({ playbackKey: sourceB, resumePosition: 80, requestId: f.loads[0].requestId });
    assert.equal(f.flow.pendingResume.value, null, "the old request cannot bind an identical entry key");
    f.flow.onPlaybackLoadPrepared({
      playbackKey: sourceB, resumePosition: 15, requestId: f.preparations[0].clientId,
    });
    f.fileLoaded();
    assert.deepEqual(f.started, [{ url: sourceB, position: 15 }]);
    assert.equal(f.loading.isLoading.value, false);
    f.preparations[0].resolve({ type: "completed", result: result(sourceB), playlistEntryCount: 1 });
    await opening;
    f.loads[0].resolve(result(sourceB));
    await previous;
    f.flow.onPlaybackLoadPrepared({ playbackKey: sourceB, resumePosition: 80, requestId: f.loads[0].requestId });
    assert.equal(f.flow.pendingResume.value, null);
    assert.equal(f.loading.loadError.value, "");
    assert.equal(f.loading.isLoading.value, false);
  } finally { f.dispose(); }
});

test("canonical recovery before the RPC completes does not replay an earlier error", async () => {
  const f = fixture();
  try {
    f.player.state.media.url = sourceB;
    const opening = f.flow.openSelectedPaths(["/media/single-entry.m3u"]);
    await settle();
    f.flow.onPlaybackLoadPrepared({
      playbackKey: sourceB, resumePosition: 15, requestId: f.preparations[0].clientId,
    });
    f.flow.onSourceLoadState({ loading: false, loadingKey: sourceB, error: "Temporary entry failure" });
    f.flow.onSourceLoadState({ loading: false, loadingKey: null, error: null });
    f.fileLoaded();
    f.playbackEvents.onPlaybackRestart();
    f.preparations[0].resolve({ type: "completed", result: result(sourceB), playlistEntryCount: 1 });
    await opening;
    assert.equal(f.loading.loadError.value, "");
    assert.equal(f.loading.isLoading.value, false);
    assert.equal(f.player.state.media.isFileLoaded, true);
    assert.equal(f.started[0].url, sourceB);
  } finally { f.dispose(); }
});

test("an external Core prepared event retires the last local request identity", async () => {
  const f = fixture();
  try {
    const opening = f.flow.playPath(sourceB);
    await settle();
    f.loads[0].resolve(result(sourceB));
    await opening;
    f.flow.onPlaybackLoadPrepared({ playbackKey: sourceC, resumePosition: 30, requestId: null });
    f.flow.onPlaybackLoadPrepared({ playbackKey: sourceB, resumePosition: 15, requestId: f.loads[0].requestId });
    assert.equal(f.player.state.media.url, sourceC);
    assert.deepEqual(f.flow.pendingResume.value, { url: sourceC, position: 30 });
  } finally { f.dispose(); }
});

test("external Core playback supersedes a local confirmation and records its actual source", async () => {
  for (const requestId of [null, "other-client-playback-42"]) {
    const confirmation = deferred<{ shouldCreate: boolean; name: string }>();
    const f = fixture({ confirmation });
    try {
      const selected = f.flow.openSelectedPaths([sourceB, sourceC]);
      await settle();
      f.preparations[0].resolve(action);
      await settle();
      const previousRequestId = f.preparations[0].clientId;
      f.flow.onPlaybackLoadPrepared({ playbackKey: sourceA, resumePosition: 35, requestId });
      f.fileLoaded();
      assert.deepEqual(f.started, [{ url: sourceA, position: 35 }]);
      confirmation.resolve({ shouldCreate: true, name: "Superseded selection" });
      await selected;
      assert.equal(f.continuations.length, 0);
      f.flow.onPlaybackLoadPrepared({
        playbackKey: sourceB, resumePosition: 50, requestId: previousRequestId,
      });
      assert.equal(f.player.state.media.url, sourceA);
      assert.equal(f.flow.pendingResume.value, null);
      assert.equal(f.loading.loadError.value, "");
      assert.equal(f.loading.isLoading.value, false);
    } finally { f.dispose(); }
  }
});

test("an external Core task cannot be replaced by a late local RPC result", async () => {
  const f = fixture();
  try {
    const opening = f.flow.playPath(sourceB);
    await settle();
    f.flow.onPlaybackLoadPrepared({ playbackKey: sourceA, resumePosition: 35, requestId: null });
    f.fileLoaded();
    f.loads[0].resolve(result(sourceB));
    await opening;
    f.flow.onPlaybackLoadPrepared({
      playbackKey: sourceB, resumePosition: 0, requestId: f.loads[0].requestId,
    });
    assert.equal(f.player.state.media.url, sourceA);
    assert.deepEqual(f.started, [{ url: sourceA, position: 35 }]);
    assert.equal(f.flow.pendingResume.value, null);
  } finally { f.dispose(); }
});

test("editing or stopping playback invalidates pending command results", async () => {
  for (const stop of [false, true]) {
    const f = fixture();
    try {
      const opening = f.flow.playPath(sourceA);
      await settle();
      if (stop) await f.flow.onStopPlayback();
      else f.flow.onUpdateUrl(sourceB);
      f.flow.onPlaybackLoadPrepared({ playbackKey: sourceA, resumePosition: 45, requestId: f.loads[0].requestId });
      f.loads[0].reject(new Error("Late old failure"));
      await opening;
      assert.equal(f.loading.loadError.value, "");
      assert.equal(f.loading.isLoading.value, false);
      assert.equal(f.player.state.media.url, stop ? sourceA : sourceB);
    } finally { f.dispose(); }
  }
});

test("all manually entered sources are submitted before playback errors are classified", async () => {
  for (const source of ["Hellotest", "dvd://"]) {
    const f = fixture();
    try {
      f.flow.onUpdateUrl(source);
      const opening = f.flow.onLoadFile();
      await settle();
      assert.deepEqual(f.preparations[0].sources, [source]);
      f.preparations[0].resolve({ type: "completed", result: result(source), playlistEntryCount: null });
      await opening;
      assert.equal(f.player.state.media.url, source);
      assert.equal(f.loading.loadError.value, "");
    } finally { f.dispose(); }
  }
});
