import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createRenderer, reactive, ref } from "vue";
import ts from "typescript";
import type { PlayerApi } from "../src/composables/usePlaybackController.ts";
import type { CastSnapshotDto } from "../src/core-client/generated/CastSnapshotDto.ts";
import type { PlaylistSourceClient } from "../src/core-client/PlaylistSourceClient.ts";
import type { PlaylistSourceContinuationResultDto } from "../src/core-client/generated/PlaylistSourceContinuationResultDto.ts";
import type { PreparePlaylistSourceOperationResultDto } from "../src/core-client/generated/PreparePlaylistSourceOperationResultDto.ts";
import type { PlaybackEventIdentity } from "../src/types/events.ts";

// Execute the real composables and Vue lifecycle with native IO replaced.
const require = createRequire(import.meta.url);
const moduleCache = new Map<string, { exports: unknown }>();
const loadModule = (file: string, mocks: Record<string, unknown> = {}): unknown => {
  const cached = moduleCache.get(file);
  if (cached) return cached.exports;
  const module = { exports: {} };
  moduleCache.set(file, module);
  const compiled = ts.transpileModule(readFileSync(file, "utf8"), {
    compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.CommonJS },
  });
  const localRequire = (name: string): unknown => {
    if (Object.hasOwn(mocks, name)) return mocks[name];
    if (name === "./useUiStateStore") return { loadUiState: async () => null };
    if (name.startsWith(".")) return loadModule(path.resolve(path.dirname(file), `${name}.ts`));
    return require(name);
  };
  new Function("require", "module", "exports", compiled.outputText)(localRequire, module, module.exports);
  return module.exports;
};
const previewRequests: Array<{ generation: number } & ReturnType<typeof deferred<unknown>>> = [];
const { usePlaybackFlow } = loadModule(fileURLToPath(
  new URL("../src/composables/usePlaybackFlow.ts", import.meta.url),
), {
  "@tauri-apps/api/core": {
    invoke: (command: string, { generation }: { generation: number }) => {
      assert.equal(command, "get_seek_preview_layout");
      const request = { generation, ...deferred<unknown>() };
      previewRequests.push(request);
      return request.promise;
    },
  },
}) as typeof import("../src/composables/usePlaybackFlow.ts");
const { usePlaybackLoadingState } = loadModule(fileURLToPath(
  new URL("../src/composables/usePlaybackLoadingState.ts", import.meta.url),
)) as typeof import("../src/composables/usePlaybackLoadingState.ts");
const { useAppPlaybackEvents } = loadModule(fileURLToPath(
  new URL("../src/composables/useAppPlaybackEvents.ts", import.meta.url),
)) as typeof import("../src/composables/useAppPlaybackEvents.ts");
const { usePlaybackSeekActions } = loadModule(fileURLToPath(
  new URL("../src/composables/usePlaybackSeekActions.ts", import.meta.url),
)) as typeof import("../src/composables/usePlaybackSeekActions.ts");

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
const supersededResult = (): PlaylistSourceContinuationResultDto => ({
  ...result(""), playbackKey: null, superseded: true,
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
  stopPlayback?: PlayerApi["stopPlayback"];
  createHistory?: () => Parameters<typeof usePlaybackFlow>[0]["history"] &
    Parameters<typeof useAppPlaybackEvents>[0]["history"];
  recordStop?: Parameters<typeof usePlaybackFlow>[0]["history"]["recordStop"];
  restoreWindowAfterStop?: (isCurrent: () => boolean) => Promise<void>;
} = {}) => {
  const loads: Array<{ key: string; requestId?: string } & ReturnType<typeof deferred<PlaylistSourceContinuationResultDto>>> = [];
  const preparations: Array<{ sources: string[]; clientId: string } & ReturnType<typeof deferred<PreparePlaylistSourceOperationResultDto>>> = [];
  const continuations: Array<{ clientId: string } & ReturnType<typeof deferred<PlaylistSourceContinuationResultDto>>> = [];
  const started: Array<{ url: string; position: number }> = [];
  let confirmationCount = 0;
  let artworkCaptures = 0;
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
    stopPlayback: options.stopPlayback ?? (async () => {}),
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
  let history: ReturnType<NonNullable<typeof options.createHistory>> | undefined;
  const app = renderer.createApp({ setup: () => {
    history = options.createHistory?.();
    flow = usePlaybackFlow({
      isMacOS: false, player, playlistSourceClient, loadingState: loading,
      tracks: { resetTracks: () => {} },
      history: history ?? {
        isCastOutput: ref(false), wasLivePlayback: () => false,
        updateTitle: () => {}, recordStop: options.recordStop ?? (async () => {}),
      },
      nowPlaying: { clearArtwork: () => {}, clearNowPlaying: () => {} },
      hideAllMenus: () => {}, isInfoOpen: ref(false), onPlaybackIntent: options.onPlaybackIntent,
      restoreWindowAfterStop: options.restoreWindowAfterStop,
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
    historyLiveStatus: flow.historyLiveStatus,
    history: history ?? {
      markPlaybackStarted: (url, position) => { started.push({ url, position }); },
      recordProgress: () => {},
    },
    nowPlaying: { updateNowPlayingMetadata: () => {}, captureNowPlayingArtwork: async () => { artworkCaptures++; } },
    pendingResume: flow.pendingResume, isLoopOne: ref(false), loadingState: loading,
  });
  return {
    player, loading, flow, loads, preparations, continuations, started, playbackEvents,
    fileLoaded: (identity: PlaybackEventIdentity | null = { generation: 1, playbackKey: player.state.media.url }) => {
      if (!flow.acceptPlaybackEvent(identity)) return false;
      player.state.media.isFileLoaded = true;
      player.state.media.lastLoadedUrl = player.state.media.url;
      playbackEvents.onFileLoaded();
      return true;
    },
    playbackRestart: (identity: PlaybackEventIdentity | null = { generation: 1, playbackKey: player.state.media.url }) => {
      if (!flow.acceptPlaybackEvent(identity)) return false;
      playbackEvents.onPlaybackRestart();
      return true;
    },
    get artworkCaptures() { return artworkCaptures; },
    get confirmationCount() { return confirmationCount; },
    dispose: () => app.unmount(),
  };
};

const sourceA = "https://media.example/previous.mp4";
const sourceB = "/media/B.mp4";
const sourceC = "/media/C.mp4";

test("the HLS rendition overrides the master hint regardless of file_loaded and command order", async () => {
  for (const loadedFirst of [false, true]) {
    const f = fixture();
    try {
      const playbackKey = "https://media.example/index.m3u8";
      const opening = f.flow.openSelectedPaths([playbackKey]);
      await settle();
      const prepare = f.preparations[0];
      const identity = { generation: 1, playbackKey };
      f.flow.onPlaybackLoadPrepared({ ...identity, resumePosition: 0, requestId: prepare.clientId });
      const loaded = () => f.fileLoaded({ ...identity, hls: { isLive: false, seekable: true } });
      if (loadedFirst) assert.ok(loaded());
      prepare.resolve({
        type: "completed", playlistEntryCount: null, result: { ...result(playbackKey), isLivePlayback: true },
      });
      await opening;
      if (!loadedFirst) {
        assert.equal(f.flow.canSeek.value, false);
        assert.ok(loaded());
      }
      assert.equal(f.player.state.media.isLivePlayback, false);
      assert.equal(f.flow.canSeek.value, false, "wait for the duration snapshot");
      f.player.state.playback.duration = 15;
      assert.equal(f.flow.canSeek.value, true, "short recordings are also VOD");
      f.player.state.playback.duration = 5897.304;
      assert.ok(f.playbackRestart(identity));
      assert.equal(f.flow.canSeek.value, true);
      const positions: number[] = [];
      f.player.seek = async (position) => { positions.push(position); };
      const actions = usePlaybackSeekActions({ player: f.player, ...f.flow });
      await actions.onSeek(1800);
      assert.deepEqual(positions, [1800]);
    } finally { f.dispose(); }
  }
});

test("live HLS keeps its badge and only a full finite DVR timeline permits seeking", async () => {
  const f = fixture();
  try {
    const playbackKey = "https://media.example/channel.m3u8";
    const identity = { generation: 1, playbackKey };
    const opening = f.flow.openSelectedPaths(["/media/channels.m3u"]);
    await settle();
    const prepare = f.preparations[0];
    f.flow.onPlaybackLoadPrepared({ ...identity, resumePosition: 0, requestId: prepare.clientId });
    prepare.resolve({
      type: "completed", playlistEntryCount: 1, result: { ...result(playbackKey), isLivePlayback: true },
    });
    await opening;
    assert.ok(f.fileLoaded({ ...identity, hls: { isLive: true, seekable: false } }));
    f.player.state.playback.duration = 3600;
    f.flow.updateLivePlaybackForDuration(3600);
    assert.equal(f.player.state.media.isLivePlayback, true);
    assert.equal(f.flow.canSeek.value, false);
    const actions = usePlaybackSeekActions({ player: f.player, ...f.flow });
    f.player.seek = f.player.seekRelative = async () => assert.fail("cache-only seek");
    await actions.onSeek(90);
    await actions.onSeekRelative(-5);

    const next = { generation: 2, playbackKey };
    f.flow.onPlaybackLoadPrepared({ ...next, resumePosition: 0 });
    assert.ok(f.fileLoaded({ ...next, hls: { isLive: true, seekable: true } }));
    assert.equal(f.fileLoaded({ ...identity, hls: { isLive: false, seekable: true } }), false);
    for (const duration of [0, -1, Number.NaN, Infinity]) {
      f.player.state.playback.duration = duration;
      assert.equal(f.flow.canSeek.value, false);
    }
    f.player.state.playback.duration = 1200;
    f.flow.updateLivePlaybackForDuration(1200);
    assert.equal(f.player.state.media.isLivePlayback, true);
    assert.equal(f.flow.canSeek.value, true);

    f.flow.onPlaybackLoadStarted({ generation: 3, playbackKey: sourceB, revision: 30, requestId: null });
    assert.equal(f.player.state.media.isLivePlayback, false);
    assert.equal(f.flow.historyLiveStatus.value, undefined, "a default false is not evidence of a recording");
    f.player.state.playback.duration = 0;
    assert.equal(f.flow.canSeek.value, true, "normal files retain their original controls");
  } finally { f.dispose(); }
});

test("a receiver-accepted episode finishes loading without a local file_loaded event", () => {
  for (const preparedFirst of [false, true]) {
    const f = fixture();
    try {
      f.player.state.media.isFileLoaded = true;
      const next = { generation: 4, playbackKey: sourceB, requestId: null };
      const start = () => f.flow.onPlaybackLoadStarted({ ...next, revision: 20 });
      if (!preparedFirst) start();
      f.flow.onPlaybackLoadPrepared({ ...next, resumePosition: 0, castAccepted: true });
      if (preparedFirst) start();
      f.flow.onSourceLoadState({ loading: true, loadingKey: sourceB, error: null, revision: 20 });
      f.flow.onSourceLoadState({ loading: false, loadingKey: null, error: null, revision: 21 });
      assert.equal(f.player.state.media.url, sourceB);
      assert.equal(f.player.state.media.isFileLoaded, true);
      assert.equal(f.loading.isLoading.value, false);
      assert.equal(f.loading.loadError.value, "");
      assert.equal(f.started.length, 0, "no synthetic local success");
      assert.equal(f.flow.castMirrorPending.value, true);
      assert.equal(f.fileLoaded(next), true, "a later local success still binds to this load");
      assert.equal(f.flow.castMirrorPending.value, false);
      assert.equal(f.started.length, 1);
    } finally { f.dispose(); }
  }
});

test("a recovery error arriving before the cast load events survives a delayed start", () => {
  const f = fixture();
  try {
    const next = { generation: 4, playbackKey: sourceB, requestId: null };
    const error = "Casting ended and local playback is unavailable. Retry to play on this device.";
    f.flow.onSourceLoadState({ loading: false, loadingKey: sourceB, error, revision: 25 });
    f.flow.onPlaybackLoadPrepared({ ...next, resumePosition: 0, castAccepted: true });
    f.flow.onPlaybackLoadStarted({ ...next, revision: 20 });
    assert.equal(f.loading.loadError.value, error);
    assert.equal(f.loading.failedUrl.value, sourceB);
    assert.equal(f.loading.isLoading.value, false);
    f.loading.clearLoadError();
    f.flow.onSourceLoadState({ loading: false, loadingKey: sourceB, error, revision: 26 });
    assert.equal(f.loading.loadError.value, "");
  } finally { f.dispose(); }
});

test("leaving a cast with no local copy offers a single retry of the affected episode", async () => {
  const f = fixture();
  try {
    f.player.state.media.isFileLoaded = true;
    const next = { generation: 4, playbackKey: sourceB, requestId: null };
    f.flow.onPlaybackLoadStarted({ ...next, revision: 20 });
    f.flow.onPlaybackLoadPrepared({ ...next, resumePosition: 0, castAccepted: true });
    const error = "The cast stream was interrupted and local playback is unavailable. Retry to play on this device.";
    const failure = { loading: false, loadingKey: sourceB, error, revision: 25 };
    f.flow.onSourceLoadState(failure);
    assert.equal(f.loading.loadError.value, error);
    assert.equal(f.flow.castMirrorPending.value, false);
    assert.equal(f.player.state.media.isFileLoaded, false);
    assert.equal(f.loading.isLoading.value, false);
    const retry = f.flow.onRetryFailedLoad();
    await settle();
    assert.deepEqual(f.loads.map((load) => load.key), [sourceB]);
    assert.equal(f.loading.loadError.value, "");
    const reopened = { generation: 5, playbackKey: sourceB, requestId: f.loads[0].requestId };
    f.flow.onPlaybackLoadStarted({ ...reopened, revision: 29 });
    f.flow.onPlaybackLoadPrepared({ ...reopened, resumePosition: 12 });
    f.flow.onPlaybackLoadPrepared({ ...next, resumePosition: 0, castAccepted: true });
    assert.equal(f.flow.castMirrorPending.value, false);
    assert.equal(f.loading.isLoading.value, true);
    f.loads[0].resolve(result(sourceB));
    await retry;
    assert.equal(f.fileLoaded(reopened), true);
    assert.equal(f.player.state.media.isFileLoaded, true);
    assert.equal(f.loading.isLoading.value, false);
  } finally { f.dispose(); }
});

const openCastMirror = (f: ReturnType<typeof fixture>) => {
  f.player.state.media.isFileLoaded = true;
  const current = { generation: 4, playbackKey: sourceA, requestId: null };
  f.flow.onSourceLoadState({ loading: true, loadingKey: sourceA, error: null, revision: 20 });
  f.flow.onPlaybackLoadStarted({ ...current, revision: 20 });
  f.flow.onPlaybackLoadPrepared({ ...current, resumePosition: 0, castAccepted: true });
  f.flow.onSourceLoadState({ loading: false, loadingKey: null, error: null, revision: 21 });
  return current;
};

const retryCastMirror = async (f: ReturnType<typeof fixture>, error: string) => {
  assert.equal(f.loading.isLoading.value, false);
  assert.equal(f.flow.castMirrorPending.value, false);
  assert.equal(f.player.state.media.isFileLoaded, false);
  assert.equal(f.loading.loadError.value, error);
  const retry = f.flow.onRetryFailedLoad();
  await settle();
  assert.deepEqual(f.loads.map((load) => load.key), [sourceA]);
  const reopened = { generation: 6, playbackKey: sourceA, requestId: f.loads[0].requestId };
  f.flow.onPlaybackLoadStarted({ ...reopened, revision: 30 });
  f.flow.onPlaybackLoadPrepared({ ...reopened, resumePosition: 12 });
  f.loads[0].resolve(result(sourceA));
  await retry;
  assert.equal(f.fileLoaded(reopened), true);
  assert.equal(f.loading.isLoading.value, false);
  assert.equal(f.loading.loadError.value, "");
};

test("disconnecting during Next keeps the current mirror's recovery and never waits for the cancelled item", async () => {
  const f = fixture();
  try {
    openCastMirror(f);
    f.playbackEvents.onEndFile({ reason: "error" });
    // Direction navigation reserves the current key without announcing a new load.
    f.flow.onSourceLoadState({ loading: true, loadingKey: sourceA, error: null, revision: 22 });
    assert.equal(f.loading.isLoading.value, false);
    assert.equal(f.loading.loadError.value, "");
    const error = "Casting ended and local playback is unavailable. Retry to play on this device.";
    f.flow.onSourceLoadState({ loading: false, loadingKey: sourceA, error, revision: 23 });
    await retryCastMirror(f, error);
  } finally { f.dispose(); }
});

test("a rejected cast PlaySource leaves the current mirror eligible for late file_loaded or recovery", async () => {
  for (const loaded of [true, false]) {
    const f = fixture();
    try {
      const current = openCastMirror(f);
      f.flow.onSourceLoadState({ loading: true, loadingKey: sourceB, error: null, revision: 22 });
      f.flow.onSourceLoadState({ loading: false, loadingKey: null, error: null, revision: 23 });
      assert.equal(f.player.state.media.url, sourceA);
      assert.equal(f.loading.isLoading.value, false);
      assert.equal(f.flow.castMirrorPending.value, true);
      if (loaded) {
        assert.equal(f.fileLoaded(current), true);
        assert.equal(f.flow.castMirrorPending.value, false);
        assert.equal(f.player.state.media.isFileLoaded, true);
        assert.deepEqual(f.started, [{ url: sourceA, position: 0 }]);
      } else {
        // The receiver stopped before the paused local mirror failed.
        f.flow.onSourceLoadState({ loading: false, loadingKey: null, error: null, revision: 24 });
        const error = "The cast stream was interrupted and local playback is unavailable. Retry to play on this device.";
        f.flow.onSourceLoadState({ loading: false, loadingKey: sourceA, error, revision: 25 });
        await retryCastMirror(f, error);
      }
    } finally { f.dispose(); }
  }
});

test("cast navigation drops the previous episode title even when prepared arrives before started", () => {
  for (const preparedFirst of [false, true]) {
    const f = fixture();
    try {
      f.player.state.media.url = sourceA;
      f.player.state.media.title = "Episode A";
      const next = { generation: 2, playbackKey: sourceB, requestId: null };
      const start = () => f.flow.onPlaybackLoadStarted({ ...next, revision: 10 });
      if (!preparedFirst) start();
      f.flow.onPlaybackLoadPrepared({ ...next, resumePosition: 0 });
      assert.equal(f.fileLoaded(next), true);
      assert.equal(f.player.state.media.title, "");
      f.player.state.media.title = "Episode B";
      start();
      assert.equal(f.player.state.media.title, "Episode B");
    } finally { f.dispose(); }
  }
});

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
    f.flow.onPlaybackLoadPrepared({ generation: 1, playbackKey: sourceA, resumePosition: 50, requestId: f.loads[0].requestId });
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
    f.flow.onPlaybackLoadStarted({ generation: 1, playbackKey: sourceB, requestId: f.preparations[0].clientId, revision: 10 });
    f.flow.onSourceLoadState({ loading: false, loadingKey: sourceB, error: "Preparation failed", revision: 11 });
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

test("stopping the previous media preserves a YouTube preparation error and its retry", async () => {
  const f = fixture();
  const youtube = "https://www.youtube.com/watch?v=X0-3a2B_yZ1";
  const error = "YouTube requires sign-in verification. Configure Browser Cookies in Settings, then try again.";
  try {
    const playing = f.flow.playPath(sourceA);
    await settle();
    const previous = { generation: 1, playbackKey: sourceA };
    f.flow.onPlaybackLoadPrepared({ ...previous, requestId: f.loads[0].requestId, resumePosition: 15 });
    f.loads[0].resolve(result(sourceA));
    await playing;
    assert.equal(f.fileLoaded(previous), true);
    f.player.state.playback.isPlaying = true;

    const opening = f.flow.openSelectedPaths([youtube]);
    await settle();
    f.flow.onPlaybackLoadStarted({
      generation: 2, playbackKey: youtube, requestId: f.preparations[0].clientId, revision: 10,
    });
    f.flow.onSourceLoadState({ loading: false, loadingKey: youtube, error, revision: 11 });
    f.preparations[0].reject(new Error(error));
    await opening;

    f.playbackEvents.onEndFile({ reason: "stop" });
    assert.equal(f.fileLoaded(previous), false);
    assert.equal(f.playbackRestart(previous), false);
    assert.equal(f.loading.isLoading.value, false);
    assert.equal(f.loading.loadError.value, error);
    assert.equal(f.loading.failedUrl.value, youtube);
    assert.equal(f.player.state.media.isFileLoaded, false);
    assert.equal(f.player.state.playback.isPlaying, false);
    assert.deepEqual(f.started, [{ url: sourceA, position: 15 }]);

    const retry = f.flow.onRetryFailedLoad();
    await settle();
    assert.deepEqual(f.preparations[1].sources, [youtube]);
    assert.notEqual(f.preparations[1].clientId, f.preparations[0].clientId);
    assert.equal(f.loading.loadError.value, "");
    const next = { generation: 3, playbackKey: youtube };
    f.flow.onPlaybackLoadPrepared({ ...next, requestId: f.preparations[1].clientId, resumePosition: 0 });
    f.preparations[1].resolve({ type: "completed", result: result(youtube), playlistEntryCount: null });
    await retry;
    assert.equal(f.fileLoaded(next), true);
    assert.equal(f.loading.isLoading.value, false);
    assert.deepEqual(f.started.at(-1), { url: youtube, position: 0 });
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
    f.flow.onPlaybackLoadPrepared({ generation: 1, playbackKey: sourceA, resumePosition: 60, requestId: f.loads[0].requestId });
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
    assert.equal(f.loading.isLoading.value, true);
    assert.equal(f.loading.loadingUrl.value, sourceA);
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
    f.flow.onPlaybackLoadPrepared({ generation: 1, playbackKey: canonical, resumePosition: 25, requestId: f.loads[0].requestId });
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
    f.flow.onPlaybackLoadPrepared({ generation: 1, playbackKey: canonical, resumePosition: 15, requestId: f.loads[1].requestId });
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
    f.flow.onPlaybackLoadPrepared({ generation: 1,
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
    f.flow.onPlaybackLoadPrepared({ generation: 1, playbackKey: sourceB, resumePosition: 80, requestId: f.loads[0].requestId });
    assert.equal(f.flow.pendingResume.value, null, "the old request cannot bind an identical entry key");
    f.flow.onPlaybackLoadPrepared({ generation: 1,
      playbackKey: sourceB, resumePosition: 15, requestId: f.preparations[0].clientId,
    });
    f.fileLoaded();
    assert.deepEqual(f.started, [{ url: sourceB, position: 15 }]);
    assert.equal(f.loading.isLoading.value, false);
    f.preparations[0].resolve({ type: "completed", result: result(sourceB), playlistEntryCount: 1 });
    await opening;
    f.loads[0].resolve(result(sourceB));
    await previous;
    f.flow.onPlaybackLoadPrepared({ generation: 1, playbackKey: sourceB, resumePosition: 80, requestId: f.loads[0].requestId });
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
    f.flow.onPlaybackLoadPrepared({ generation: 1,
      playbackKey: sourceB, resumePosition: 15, requestId: f.preparations[0].clientId,
    });
    f.flow.onSourceLoadState({ loading: false, loadingKey: sourceB, error: "Temporary entry failure" });
    f.flow.onSourceLoadState({ loading: false, loadingKey: null, error: null });
    f.fileLoaded();
    f.playbackRestart();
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
    f.flow.onPlaybackLoadPrepared({ generation: 1, playbackKey: sourceC, resumePosition: 30, requestId: null });
    f.flow.onPlaybackLoadPrepared({ generation: 1, playbackKey: sourceB, resumePosition: 15, requestId: f.loads[0].requestId });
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
      f.flow.onPlaybackLoadPrepared({ generation: 1, playbackKey: sourceA, resumePosition: 35, requestId });
      f.fileLoaded();
      assert.deepEqual(f.started, [{ url: sourceA, position: 35 }]);
      confirmation.resolve({ shouldCreate: true, name: "Superseded selection" });
      await selected;
      assert.equal(f.continuations.length, 0);
      f.flow.onPlaybackLoadPrepared({ generation: 1,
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
    f.flow.onPlaybackLoadPrepared({ generation: 1, playbackKey: sourceA, resumePosition: 35, requestId: null });
    f.fileLoaded();
    f.loads[0].resolve(result(sourceB));
    await opening;
    f.flow.onPlaybackLoadPrepared({ generation: 1,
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
      f.flow.onPlaybackLoadPrepared({ generation: 1, playbackKey: sourceA, resumePosition: 45, requestId: f.loads[0].requestId });
      f.loads[0].reject(new Error("Late old failure"));
      await opening;
      assert.equal(f.loading.loadError.value, "");
      assert.equal(f.loading.isLoading.value, false);
      assert.equal(f.player.state.media.url, stop ? sourceA : sourceB);
    } finally { f.dispose(); }
  }
});

test("window restoration and stop finish before a delayed history write that fails", async (t) => {
  const history = deferred<void>();
  const restore = deferred<void>();
  const warn = t.mock.method(console, "warn", () => {});
  const f = fixture({
    recordStop: () => history.promise,
    restoreWindowAfterStop: (isCurrent) => {
      assert.equal(isCurrent(), true);
      return restore.promise;
    },
  });
  try {
    f.player.state.media.url = sourceA;
    f.player.state.media.isFileLoaded = true;
    let stopped: boolean | undefined;
    const stopping = f.flow.onStopPlayback().then((result) => { stopped = result; });
    await settle();
    assert.equal(f.player.state.media.isFileLoaded, true, "the window is still being restored");
    assert.equal(stopped, undefined);

    restore.resolve();
    await settle();
    assert.equal(stopped, true, "history persistence must not delay the stop");
    assert.equal(f.player.state.media.isFileLoaded, false);

    history.reject(new Error("History write failed"));
    await stopping;
    await settle();
    assert.equal(warn.mock.callCount(), 1);
  } finally {
    restore.resolve();
    history.resolve();
    f.dispose();
  }
});

const historyFixture = () => {
  const initial: CastSnapshotDto = {
    revision: 0, phase: "idle", sessionId: null, mediaTitle: null, device: null, lastError: null,
    position: 0, duration: 0, volume: 100, muted: false, seekable: false,
  };
  let publish!: (snapshot: CastSnapshotDto) => void;
  let revision = 0;
  const setPhase = (phase: CastSnapshotDto["phase"], sessionId: string | null = "cast") =>
    publish({ ...initial, phase, sessionId, revision: ++revision });
  const commands: string[] = [];
  const historyPath = fileURLToPath(new URL("../src/composables/usePlaybackHistory.ts", import.meta.url));
  moduleCache.delete(historyPath);
  const { usePlaybackHistory } = loadModule(historyPath, {
    "../core-client/tauriCastingClient": { tauriCastingClient: {
      subscribe: (listener: typeof publish) => { publish = listener; return () => {}; },
      getSnapshot: async () => initial,
      getDevices: async () => [],
      discover: async () => [],
    } },
    "@tauri-apps/api/core": { invoke: async (command: string) => { commands.push(command); return []; } },
  }) as typeof import("../src/composables/usePlaybackHistory.ts");
  return { usePlaybackHistory, setPhase, commands };
};

test("receiving playback leaves no history or reusable address after Stop", async () => {
  const { usePlaybackHistory, commands } = historyFixture();
  let history!: ReturnType<typeof usePlaybackHistory>;
  const f = fixture({ createHistory: () => history = usePlaybackHistory() });
  try {
    await settle();
    commands.length = 0;
    const playbackKey = "soia-receiver://session";
    const identity = { generation: 100, playbackKey, requestId: null };
    f.flow.onPlaybackLoadStarted({ ...identity, revision: 200 });
    f.flow.onPlaybackLoadPrepared({ ...identity, resumePosition: 0 });
    assert.equal(f.fileLoaded(identity), true);
    history.recordProgress(playbackKey, 15, 80, true);
    history.updateTitle(playbackKey, "接收测试");
    await history.recordExternalTrack(playbackKey, "sub", "clip.srt");
    await history.recordStop(playbackKey, 16, 80);
    f.flow.onPlaybackLoadCancelled(identity);
    assert.equal(f.player.state.media.url, "");
    assert.equal(f.player.state.media.lastLoadedUrl, "");
    assert.deepEqual(history.history.value, []);
    assert.deepEqual(commands, []);
    await history.recordStop("local.mp4", 16, 80);
    assert.equal(history.history.value[0]?.path, "local.mp4");
    assert.deepEqual(commands, ["save_play_history_progress_entry"]);
  } finally { f.dispose(); }
});

test("received live streams keep the Live badge until Stop or a different item takes over", () => {
  const f = fixture();
  try {
    const receive = (generation: number, receiverLive: boolean) => {
      const identity = { generation, playbackKey: `soia-receiver://${generation}`, requestId: null };
      f.flow.onPlaybackLoadStarted({ ...identity, revision: generation });
      f.flow.onPlaybackLoadPrepared({ ...identity, resumePosition: 0 });
      assert.ok(f.fileLoaded({ ...identity, receiverLive }));
      return identity;
    };
    const live = receive(1, true);
    assert.ok(f.playbackRestart(live));
    f.player.state.playback.duration = 3600;
    f.flow.updateLivePlaybackForDuration(3600);
    assert.equal(f.player.state.media.isLivePlayback, true);
    assert.equal(f.flow.canSeek.value, false);

    receive(2, false);
    assert.equal(f.fileLoaded({ ...live, receiverLive: true }), false);
    assert.equal(f.player.state.media.isLivePlayback, false);
    assert.equal(f.flow.canSeek.value, true);

    const next = receive(3, true);
    assert.equal(f.player.state.media.isLivePlayback, true);
    f.flow.onPlaybackLoadCancelled(next);
    assert.equal(f.player.state.media.isLivePlayback, false);
    assert.equal(f.player.state.playback.duration, 0);
    assert.equal(f.fileLoaded({ ...next, receiverLive: true }), false);
    assert.equal(f.artworkCaptures, 0);
    const local = { generation: 4, playbackKey: sourceA };
    f.flow.onPlaybackLoadPrepared({ ...local, resumePosition: 0 });
    assert.ok(f.fileLoaded(local));
    assert.equal(f.artworkCaptures, 1);
  } finally { f.dispose(); }
});

test("a confirmed recording clears an old live badge while an omitted status preserves it", async () => {
  const { usePlaybackHistory } = historyFixture();
  let history!: ReturnType<typeof usePlaybackHistory>;
  const f = fixture({ createHistory: () => history = usePlaybackHistory() });
  try {
    await settle();
    const path = "https://media.example/index.m3u8";
    history.markPlaybackStarted(path, 0, 0, "Channel", true);
    history.markPlaybackStarted(path, 0);
    assert.equal(history.history.value[0].isLivePlayback, true);
    history.markPlaybackStarted(path, 0, 5897.304, "Recording", false);
    assert.equal(history.history.value[0].isLivePlayback, false);
  } finally { f.dispose(); }
});

test("IPTV history survives a direct load without HLS evidence, but confirmed recordings clear it", async () => {
  for (const [playbackKey, fromHistory, recording] of [
    ["https://media.example/channel.ts", true, false],
    ["https://media.example/channel", false, false],
    ["/media/master.m3u8", true, true],
  ] as const) {
    const { usePlaybackHistory, commands } = historyFixture();
    let history!: ReturnType<typeof usePlaybackHistory>;
    const f = fixture({ createHistory: () => history = usePlaybackHistory() });
    try {
      await settle();
      history.markPlaybackStarted(playbackKey, 0, 0, "Channel", true);
      const opening = fromHistory
        ? f.flow.onPlayHistory(history.history.value[0])
        : f.flow.openSelectedPaths([playbackKey]);
      await settle();
      const prepare = f.preparations[0];
      const identity = { generation: 1, playbackKey };
      f.flow.onPlaybackLoadPrepared({ ...identity, resumePosition: 0, requestId: prepare.clientId });
      // The master is tentatively live. Bare IPTV links return the default false.
      const hint = recording ? { ...result(playbackKey), isLivePlayback: true } : result(playbackKey);
      prepare.resolve({ type: "completed", playlistEntryCount: null, result: hint });
      await opening;
      assert.ok(f.fileLoaded(recording ? { ...identity, hls: { isLive: false, seekable: true } } : identity));
      assert.equal(history.history.value[0].isLivePlayback, !recording);
      f.player.state.playback.duration = 12;
      assert.equal(f.player.state.media.isLivePlayback, !recording);
      assert.equal(f.flow.canSeek.value, recording);
      f.playbackEvents.onProgress({ time_pos: 6, duration: 12, is_playing: true });
      assert.equal(history.history.value[0].isLivePlayback, !recording);
      await f.flow.onStopPlayback();
      assert.equal(history.history.value[0].isLivePlayback, !recording);
      assert.ok(commands.includes("stage_play_history_entry"));
      assert.ok(commands.includes("save_play_history_progress_entry"));
    } finally { f.dispose(); }
  }
});

test("cast progress stays in memory through pause, seek and stop without overwriting Core history", async () => {
  const { usePlaybackHistory, setPhase, commands } = historyFixture();
  let history!: ReturnType<typeof usePlaybackHistory>;
  const f = fixture({
    createHistory: () => history = usePlaybackHistory(),
    stopPlayback: async () => {
      // The final playback event precedes the inactive cast snapshot and command resolution.
      history.recordProgress(sourceA, 48, 600, false);
      setPhase("idle", null);
    },
  });
  try {
    await settle();
    f.player.state.media.url = sourceA;
    f.player.state.media.isFileLoaded = true;
    f.player.state.playback.currentTime = 46;
    setPhase("loading");
    history.recordProgress(sourceA, 30, 600, true);
    history.recordProgress(sourceA, 32, 600, false);
    assert.equal(history.history.value[0].lastPosition, 30);
    setPhase("playing");
    history.recordProgress(sourceA, 0, 600, true);
    assert.equal(history.history.value[0].lastPosition, 30);
    for (const [phase, position] of [["playing", 41], ["buffering", 42], ["paused", 0], ["stopped", 46]] as const) {
      setPhase(phase);
      history.recordProgress(sourceA, position, 600, phase === "playing");
      assert.equal(history.history.value[0].lastPosition, position);
    }
    assert.equal(await f.flow.onStopPlayback(), true);
    assert.equal(history.isCastOutput.value, false);
    assert.equal(history.history.value[0].lastPosition, 48);
  } finally { f.dispose(); }
  assert.deepEqual(commands, ["load_play_history", "stage_play_history_entry"]);
});

test("a newer playback skips history and window restoration if the native stop is still pending", async () => {
  const nativeStop = deferred<void>();
  let restorations = 0;
  let historyWrites = 0;
  const f = fixture({
    stopPlayback: () => nativeStop.promise,
    recordStop: async () => { historyWrites += 1; },
    restoreWindowAfterStop: async () => { restorations += 1; },
  });
  try {
    f.player.state.media.url = sourceA;
    f.player.state.media.isFileLoaded = true;
    const stopping = f.flow.onStopPlayback();
    const opening = f.flow.playPath(sourceB);
    await settle();
    nativeStop.resolve();
    assert.equal(await stopping, false);
    assert.equal(historyWrites, 0);
    assert.equal(restorations, 0);
    assert.equal(f.player.state.media.url, sourceB);
    assert.equal(f.loading.loadingUrl.value, sourceB);
    f.loads[0].resolve(result(sourceB));
    await opening;
  } finally { f.dispose(); }
});

test("a newer playback invalidates window restoration already in progress", async () => {
  const restore = deferred<void>();
  let restored = false;
  const f = fixture({
    restoreWindowAfterStop: async (isCurrent) => {
      assert.equal(isCurrent(), true);
      await restore.promise;
      restored = isCurrent();
    },
  });
  try {
    f.player.state.media.url = sourceA;
    f.player.state.media.isFileLoaded = true;
    const stopping = f.flow.onStopPlayback();
    await settle();
    const opening = f.flow.playPath(sourceB);
    await settle();
    const identity = { generation: 1, playbackKey: sourceB };
    f.flow.onPlaybackLoadPrepared({ ...identity, resumePosition: 0, requestId: f.loads[0].requestId });
    assert.equal(f.fileLoaded(identity), true);
    restore.resolve();

    assert.equal(await stopping, false);
    assert.equal(restored, false);
    assert.equal(f.player.state.media.isFileLoaded, true);
    assert.equal(f.player.state.media.url, sourceB);
    f.loads[0].resolve(result(sourceB));
    await opening;
  } finally { f.dispose(); }
});

test("a native stop failure leaves media and window state active", async () => {
  const error = new Error("Native stop failed");
  let historyWrites = 0;
  let restorations = 0;
  const f = fixture({
    stopPlayback: async () => { throw error; },
    recordStop: async () => { historyWrites += 1; },
    restoreWindowAfterStop: async () => { restorations += 1; },
  });
  try {
    f.player.state.media.url = sourceA;
    f.player.state.media.isFileLoaded = true;
    await assert.rejects(f.flow.onStopPlayback(), error);
    assert.equal(historyWrites, 0);
    assert.equal(restorations, 0);
    assert.equal(f.player.state.media.isFileLoaded, true);
  } finally { f.dispose(); }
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

test("a Core-superseded direct load ends its spinner without reporting failure or history", async () => {
  const f = fixture();
  try {
    const opening = f.flow.playPath(sourceB);
    await settle();
    const requestId = f.loads[0].requestId;
    f.flow.onSourceLoadState({ loading: false, loadingKey: null, error: null });
    assert.equal(f.loading.isLoading.value, true, "Core acceptance alone does not complete an open");
    f.loads[0].resolve(supersededResult());
    await opening;
    assert.equal(f.loading.isLoading.value, false);
    assert.equal(f.loading.loadingUrl.value, "");
    assert.equal(f.loading.loadError.value, "");
    assert.equal(f.loading.failedUrl.value, "");
    assert.equal(f.flow.hideHistory.value, false);
    assert.deepEqual(f.started, []);
    f.flow.onPlaybackLoadPrepared({ generation: 1, playbackKey: sourceB, resumePosition: 15, requestId });
    assert.equal(f.flow.pendingResume.value, null, "the superseded identity is retired");
    assert.equal(f.loading.loadingUrl.value, "");
  } finally { f.dispose(); }
});

test("Core-superseded playlist preparation and continuation finish without failure or history", async () => {
  for (const phase of ["prepare", "continue"]) {
    const f = fixture();
    try {
      const opening = f.flow.openSelectedPaths([sourceB, sourceC]);
      await settle();
      if (phase === "continue") {
        f.preparations[0].resolve(action);
        await settle();
      }
      f.flow.onSourceLoadState({ loading: false, loadingKey: null, error: null });
      assert.equal(f.loading.isLoading.value, true);
      if (phase === "prepare") {
        f.preparations[0].resolve({ type: "completed", result: supersededResult(), playlistEntryCount: null });
      } else {
        f.continuations[0].resolve(supersededResult());
      }
      await opening;
      assert.equal(f.loading.isLoading.value, false, phase);
      assert.equal(f.loading.loadingUrl.value, "", phase);
      assert.equal(f.loading.loadError.value, "", phase);
      assert.equal(f.loading.failedUrl.value, "", phase);
      assert.equal(f.flow.pendingResume.value, null, phase);
      assert.deepEqual(f.started, [], phase);
    } finally { f.dispose(); }
  }
});

test("late superseded replies cannot clear a newer request's spinner", async () => {
  for (const phase of ["direct", "prepare", "continue"]) {
    const f = fixture();
    try {
      const previous = phase === "direct"
        ? f.flow.playPath(sourceB)
        : f.flow.openSelectedPaths([sourceB, sourceC]);
      await settle();
      if (phase === "continue") {
        f.preparations[0].resolve(action);
        await settle();
      }
      const latest = f.flow.playPath(sourceA);
      await settle();
      if (phase === "direct") {
        f.loads[0].resolve(supersededResult());
      } else if (phase === "prepare") {
        f.preparations[0].resolve({ type: "completed", result: supersededResult(), playlistEntryCount: null });
      } else {
        f.continuations[0].resolve(supersededResult());
      }
      await previous;
      assert.equal(f.player.state.media.url, sourceA, phase);
      assert.equal(f.loading.isLoading.value, true, phase);
      assert.equal(f.loading.loadingUrl.value, sourceA, phase);
      assert.equal(f.loading.loadError.value, "", phase);
      assert.deepEqual(f.started, [], phase);
      f.loads.at(-1)!.resolve(result(sourceA));
      await latest;
    } finally { f.dispose(); }
  }
});

test("a matching Core cancellation ends a committed load before file-loaded even after its RPC succeeds", async () => {
  for (const phase of ["direct", "prepare", "continue"]) {
    const f = fixture();
    try {
      const opening = phase === "direct"
        ? f.flow.playPath(sourceB)
        : f.flow.openSelectedPaths([sourceB, sourceC]);
      await settle();
      if (phase === "continue") {
        f.preparations[0].resolve(action);
        await settle();
      }
      const requestId = phase === "direct" ? f.loads[0].requestId : f.preparations[0].clientId;
      const prepared = { generation: 51, playbackKey: sourceB, resumePosition: 15, requestId };
      f.flow.onPlaybackLoadPrepared(prepared);
      if (phase === "direct") f.loads[0].resolve(result(sourceB));
      else if (phase === "prepare") {
        f.preparations[0].resolve({ type: "completed", result: result(sourceB), playlistEntryCount: 2 });
      } else f.continuations[0].resolve(result(sourceB));
      await opening;
      assert.equal(f.loading.isLoading.value, true, phase);
      f.flow.onPlaybackLoadCancelled({ generation: 51, playbackKey: sourceB, requestId });
      assert.equal(f.loading.isLoading.value, false, phase);
      assert.equal(f.loading.loadingUrl.value, "", phase);
      assert.equal(f.loading.loadError.value, "", phase);
      assert.equal(f.loading.failedUrl.value, "", phase);
      assert.equal(f.flow.pendingResume.value, null, phase);
      assert.deepEqual(f.started, [], phase);
      f.flow.onPlaybackLoadPrepared(prepared);
      assert.equal(f.loading.loadingUrl.value, "", "a cancelled local prepared event cannot revive the load");
      assert.equal(f.flow.pendingResume.value, null);
    } finally { f.dispose(); }
  }
});

test("Core cancellation while waiting for confirmation retires the operation before continuation", async () => {
  const confirmation = deferred<{ shouldCreate: boolean; name: string }>();
  const f = fixture({ confirmation });
  try {
    const opening = f.flow.openSelectedPaths([sourceB, sourceC]);
    await settle();
    f.preparations[0].resolve(action);
    await settle();
    const requestId = f.preparations[0].clientId;
    f.flow.onPlaybackLoadCancelled({ generation: 52, playbackKey: sourceB, requestId });
    assert.equal(f.loading.isLoading.value, false);
    assert.equal(f.loading.loadError.value, "");
    confirmation.resolve({ shouldCreate: true, name: "Cancelled selection" });
    await opening;
    assert.equal(f.continuations.length, 0);
    assert.equal(f.flow.pendingResume.value, null);
    assert.deepEqual(f.started, []);
  } finally { f.dispose(); }
});

test("an old local cancellation cannot clear a newer request for the same URL", async () => {
  const f = fixture();
  try {
    const previous = f.flow.playPath(sourceB);
    await settle();
    const oldRequestId = f.loads[0].requestId;
    f.flow.onPlaybackLoadPrepared({ generation: 60, playbackKey: sourceB, resumePosition: 10, requestId: oldRequestId });
    f.loads[0].resolve(result(sourceB));
    await previous;
    const opening = f.flow.playPath(sourceB);
    await settle();
    const cancellation = { generation: 60, playbackKey: sourceB, requestId: oldRequestId };
    f.flow.onPlaybackLoadCancelled(cancellation);
    assert.equal(f.loading.isLoading.value, true);
    assert.equal(f.loading.loadingUrl.value, sourceB);
    const requestId = f.loads[1].requestId;
    f.flow.onPlaybackLoadPrepared({ generation: 61, playbackKey: sourceB, resumePosition: 20, requestId });
    f.flow.onPlaybackLoadCancelled(cancellation);
    assert.equal(f.loading.isLoading.value, true);
    assert.deepEqual(f.flow.pendingResume.value, { url: sourceB, position: 20 });
    f.loads[1].resolve(result(sourceB));
    await opening;
  } finally { f.dispose(); }
});

test("external cancellations match the prepared generation and cannot cancel newer same-URL tasks", async () => {
  for (const requestId of [null, "other-client-playback-42"]) {
    const f = fixture();
    try {
      f.flow.onPlaybackLoadPrepared({ generation: 70, playbackKey: sourceB, resumePosition: 10, requestId });
      f.flow.onPlaybackLoadPrepared({ generation: 71, playbackKey: sourceB, resumePosition: 20, requestId });
      f.flow.onPlaybackLoadCancelled({ generation: 70, playbackKey: sourceB, requestId });
      assert.equal(f.loading.isLoading.value, true);
      assert.deepEqual(f.flow.pendingResume.value, { url: sourceB, position: 20 });
      f.flow.onPlaybackLoadCancelled({ generation: 71, playbackKey: sourceB, requestId });
      assert.equal(f.loading.isLoading.value, false);
      assert.equal(f.loading.loadError.value, "");
      assert.equal(f.flow.pendingResume.value, null);
      assert.deepEqual(f.started, []);
      const opening = f.flow.playPath(sourceB);
      await settle();
      f.flow.onPlaybackLoadCancelled({ generation: 71, playbackKey: sourceB, requestId });
      assert.equal(f.loading.isLoading.value, true, "an external cancellation cannot clear a pending local request");
      assert.equal(f.loading.loadingUrl.value, sourceB);
      f.loads[0].resolve(result(sourceB));
      await opening;
    } finally { f.dispose(); }
  }
});

test("file-loaded and restart only accept the active prepared identity", async () => {
  const f = fixture();
  try {
    const opening = f.flow.playPath(sourceB);
    await settle();
    const identity = { generation: 80, playbackKey: sourceB };
    f.flow.onPlaybackLoadPrepared({ ...identity, resumePosition: 15, requestId: f.loads[0].requestId });
    for (const stale of [null, { generation: 79, playbackKey: sourceB }, { generation: 80, playbackKey: sourceA }]) {
      assert.equal(f.fileLoaded(stale), false);
      assert.equal(f.playbackRestart(stale), false);
    }
    assert.equal(f.player.state.media.isFileLoaded, false);
    assert.equal(f.loading.isLoading.value, true);
    assert.deepEqual(f.started, []);
    assert.equal(f.fileLoaded(identity), true);
    assert.equal(f.player.state.media.isFileLoaded, true);
    assert.equal(f.player.state.media.lastLoadedUrl, sourceB);
    assert.equal(f.loading.isLoading.value, false);
    assert.deepEqual(f.started, [{ url: sourceB, position: 15 }]);
    assert.equal(f.playbackRestart(identity), true);
    f.loads[0].resolve(result(sourceB));
    await opening;
  } finally { f.dispose(); }
});

test("cancelled source snapshots and playback notifications cannot revive playback", async () => {
  const f = fixture();
  try {
    const opening = f.flow.playPath(sourceB);
    await settle();
    const identity = { generation: 81, playbackKey: sourceB };
    const requestId = f.loads[0].requestId;
    f.flow.onPlaybackLoadPrepared({ ...identity, resumePosition: 15, requestId });
    f.loads[0].resolve(result(sourceB));
    await opening;
    f.flow.onPlaybackLoadCancelled({ ...identity, requestId });
    f.flow.onSourceLoadState({ loading: true, loadingKey: sourceB, error: null });
    f.flow.onSourceLoadState({ loading: false, loadingKey: sourceB, error: "Late cancelled failure" });
    assert.equal(f.fileLoaded(identity), false);
    assert.equal(f.playbackRestart(identity), false);
    assert.equal(f.fileLoaded(null), false);
    assert.equal(f.player.state.media.isFileLoaded, false);
    assert.equal(f.player.state.media.lastLoadedUrl, "");
    assert.equal(f.loading.isLoading.value, false);
    assert.equal(f.loading.loadError.value, "");
    assert.equal(f.flow.pendingResume.value, null);
    assert.deepEqual(f.started, []);

    f.flow.onSourceLoadState({ loading: true, loadingKey: sourceC, error: null, revision: 140 });
    assert.equal(f.loading.isLoading.value, false, "an unidentified snapshot cannot revive a retired load");
    f.flow.onPlaybackLoadStarted({ generation: 82, playbackKey: sourceC, requestId: null, revision: 140 });
    assert.equal(f.loading.isLoading.value, true, "a different external source is not suppressed");
    assert.equal(f.loading.loadingUrl.value, sourceC);
    f.flow.onPlaybackLoadPrepared({ generation: 82, playbackKey: sourceC, resumePosition: 20, requestId: null });
    assert.equal(f.fileLoaded({ generation: 82, playbackKey: sourceC }), true);
    assert.deepEqual(f.started, [{ url: sourceC, position: 20 }]);
  } finally { f.dispose(); }
});

test("a new local intent permits the same source after cancellation", async () => {
  const f = fixture();
  try {
    f.flow.onPlaybackLoadPrepared({ generation: 83, playbackKey: sourceB, resumePosition: 10, requestId: null });
    f.flow.onPlaybackLoadCancelled({ generation: 83, playbackKey: sourceB, requestId: null });
    const opening = f.flow.playPath(sourceB);
    await settle();
    const identity = { generation: 84, playbackKey: sourceB };
    f.flow.onPlaybackLoadPrepared({ ...identity, resumePosition: 25, requestId: f.loads[0].requestId });
    f.flow.onSourceLoadState({ loading: true, loadingKey: sourceB, error: null });
    assert.equal(f.loading.isLoading.value, true);
    assert.equal(f.fileLoaded(identity), true);
    assert.deepEqual(f.started, [{ url: sourceB, position: 25 }]);
    f.loads[0].resolve(result(sourceB));
    await opening;
  } finally { f.dispose(); }
});

test("a local source failure retains identity for Stop to retire late playback notifications", async () => {
  const f = fixture();
  try {
    const opening = f.flow.playPath(sourceB);
    await settle();
    const identity = { generation: 85, playbackKey: sourceB };
    const requestId = f.loads[0].requestId;
    f.flow.onPlaybackLoadPrepared({ ...identity, resumePosition: 15, requestId });
    f.flow.onSourceLoadState({ loading: false, loadingKey: sourceB, error: "Source failed" });
    assert.equal(f.loading.loadError.value, "Source failed");
    assert.equal(f.flow.acceptPlaybackEvent(identity), true, "an uncancelled playlist may recover in its generation");
    f.flow.onPlaybackLoadCancelled({ ...identity, requestId });
    assert.equal(f.loading.loadError.value, "");
    assert.equal(f.fileLoaded(identity), false);
    assert.equal(f.playbackRestart(identity), false);
    assert.equal(f.player.state.media.isFileLoaded, false);
    assert.deepEqual(f.started, []);
    f.loads[0].resolve(result(sourceB));
    await opening;
    assert.equal(f.loading.isLoading.value, false);
  } finally { f.dispose(); }
});

test("seek previews follow prepared generations, including same-URL reload and cancellation", () => {
  const f = fixture();
  try {
    const seekPreview = { width: 160, height: 90, rows: 5, columns: 5, frameCount: 41 };
    const first = { generation: 1, playbackKey: sourceB, resumePosition: 0, seekPreview };
    f.flow.onPlaybackLoadPrepared(first);
    assert.deepEqual(f.flow.seekPreview.value, { generation: 1, ...seekPreview });
    const next = { generation: 2, playbackKey: sourceB, requestId: null };
    f.flow.onPlaybackLoadStarted({ ...next, revision: 2 });
    f.flow.onPlaybackLoadPrepared(first);
    assert.equal(f.flow.seekPreview.value, undefined);
    f.flow.onPlaybackLoadPrepared({ ...next, resumePosition: 0, seekPreview });
    assert.equal(f.flow.seekPreview.value?.generation, 2);
    f.flow.onPlaybackLoadCancelled(next);
    assert.equal(f.flow.seekPreview.value, undefined);
  } finally { f.dispose(); }
});

test("a deferred preview never blocks playback or overwrites a newer part or reload", async () => {
  const f = fixture();
  try {
    const part = { playbackKey: "https://www.bilibili.com/video/BV1PY411e7J6?p=4",
      resumePosition: 0, seekPreviewPending: true };
    const layout = { width: 240, height: 135, rows: 10, columns: 10, frameCount: 3, timestamps: [0, 8, 17] };
    const open = async (generation: number) => {
      f.flow.onPlaybackLoadPrepared({ ...part, generation });
      await settle();
      assert.equal(f.flow.seekPreview.value, undefined);
      assert.equal(f.fileLoaded({ ...part, generation }), true);
      const request = previewRequests.shift()!;
      assert.equal(request.generation, generation);
      return request;
    };
    const old = await open(1);
    const current = await open(2);
    old.resolve(layout);
    await settle();
    assert.equal(f.flow.seekPreview.value, undefined);
    current.resolve(layout);
    await settle();
    assert.deepEqual(f.flow.seekPreview.value, { generation: 2, ...layout });

    const cancelled = await open(3);
    f.flow.onPlaybackLoadCancelled({ ...part, generation: 3 });
    cancelled.resolve(layout);
    await settle();
    assert.equal(f.flow.seekPreview.value, undefined);
    const unavailable = await open(4);
    unavailable.reject(new Error("Preview unavailable"));
    await settle();
    assert.equal(f.flow.seekPreview.value, undefined);
    assert.equal(f.loading.loadError.value, "");
    assert.equal(f.player.state.media.isFileLoaded, true);
  } finally { f.dispose(); }
});

test("a cast waits for local output before loading a deferred preview, only once per generation", async () => {
  const { usePlaybackHistory, setPhase } = historyFixture();
  const f = fixture({ createHistory: usePlaybackHistory });
  try {
    await settle();
    setPhase("playing");
    f.flow.onPlaybackLoadPrepared({
      playbackKey: "https://www.bilibili.com/video/BV1PY411e7J6?p=4", generation: 5,
      seekPreviewPending: true, resumePosition: 0, castAccepted: true,
    });
    await settle();
    assert.equal(previewRequests.length, 0);
    setPhase("idle", null);
    await settle();
    const request = previewRequests.shift()!;
    assert.equal(request.generation, 5);
    setPhase("playing");
    await settle();
    setPhase("idle", null);
    await settle();
    assert.equal(previewRequests.length, 0);
    request.resolve({ width: 160, height: 90, rows: 10, columns: 10, frameCount: 1, timestamps: [0] });
    await settle();
    assert.equal(f.flow.seekPreview.value?.generation, 5);
  } finally { f.dispose(); }
});

test("an older external prepared event cannot overwrite a newer same-URL identity", async () => {
  const f = fixture();
  try {
    f.flow.onPlaybackLoadPrepared({ generation: 2, playbackKey: sourceB, resumePosition: 20, requestId: null });
    f.flow.onPlaybackLoadPrepared({ generation: 1, playbackKey: sourceB, resumePosition: 10, requestId: null });
    assert.equal(f.loading.isLoading.value, true);
    assert.equal(f.loading.loadingUrl.value, sourceB);
    assert.deepEqual(f.flow.pendingResume.value, { url: sourceB, position: 20 });
    assert.equal(f.flow.acceptPlaybackEvent({ generation: 1, playbackKey: sourceB }), false);
    assert.equal(f.fileLoaded({ generation: 2, playbackKey: sourceB }), true);
    assert.deepEqual(f.started, [{ url: sourceB, position: 20 }]);

    const opening = f.flow.playPath(sourceC);
    await settle();
    f.flow.onPlaybackLoadPrepared({ generation: 1, playbackKey: sourceB, resumePosition: 10, requestId: null });
    assert.equal(f.player.state.media.url, sourceC, "a new UI intent keeps the accepted generation watermark");
    assert.equal(f.loading.loadingUrl.value, sourceC);
    assert.equal(f.loading.isLoading.value, true);
    f.loads[0].resolve(result(sourceC));
    await opening;
  } finally { f.dispose(); }
});

test("external cancellation before prepared ends loading without treating an idle snapshot as cancellation", async () => {
  const f = fixture();
  try {
    const identity = { generation: 100, playbackKey: sourceB };
    f.flow.onPlaybackLoadStarted({ ...identity, requestId: null, revision: 200 });
    f.flow.onSourceLoadState({ loading: true, loadingKey: sourceB, error: null, revision: 200 });
    f.flow.onSourceLoadState({ loading: false, loadingKey: null, error: null, revision: 201 });
    assert.equal(f.loading.isLoading.value, true, "command acceptance does not complete an open");
    assert.equal(f.fileLoaded(identity), false, "started does not authorize file-loaded");
    f.flow.onPlaybackLoadCancelled({ ...identity, requestId: null });
    f.flow.onSourceLoadState({ loading: false, loadingKey: null, error: null, revision: 202 });
    assert.equal(f.loading.isLoading.value, false);
    assert.equal(f.loading.loadError.value, "");
    assert.equal(f.player.state.media.isFileLoaded, false);
    assert.deepEqual(f.started, []);
  } finally { f.dispose(); }
});

test("a new external start reveals a same-URL early failure even when the snapshot arrived first", async () => {
  for (const delayedStart of [false, true]) {
    const f = fixture();
    try {
      f.flow.onPlaybackLoadStarted({ generation: 101, playbackKey: sourceB, requestId: null, revision: 210 });
      f.flow.onPlaybackLoadCancelled({ generation: 101, playbackKey: sourceB, requestId: null });
      const next = { generation: 102, playbackKey: sourceB, requestId: null, revision: 220 };
      if (!delayedStart) f.flow.onPlaybackLoadStarted(next);
      f.flow.onSourceLoadState({ loading: true, loadingKey: sourceB, error: null, revision: 220 });
      f.flow.onSourceLoadState({ loading: false, loadingKey: sourceB, error: "New remote source preparation failed", revision: 222 });
      if (delayedStart) {
        assert.equal(f.loading.loadError.value, "", "the cancelled key remains guarded until its new start is identified");
        f.flow.onSourceLoadState({ loading: true, loadingKey: sourceB, error: null, revision: 221 });
        f.flow.onPlaybackLoadStarted(next);
      }
      assert.equal(f.loading.isLoading.value, false);
      assert.equal(f.loading.loadError.value, "New remote source preparation failed");
      assert.equal(f.loading.failedUrl.value, sourceB);
      assert.equal(f.fileLoaded({ generation: 102, playbackKey: sourceB }), false);
      assert.deepEqual(f.started, []);
    } finally { f.dispose(); }
  }
});

test("old starts, cancellations and snapshots cannot alter a newer same-URL external attempt", async () => {
  const f = fixture();
  try {
    const old = { generation: 103, playbackKey: sourceB, requestId: null, revision: 230 };
    f.flow.onPlaybackLoadStarted(old);
    f.flow.onPlaybackLoadCancelled(old);
    const next = { generation: 104, playbackKey: sourceB, requestId: null, revision: 240 };
    f.flow.onPlaybackLoadStarted(next);
    f.flow.onPlaybackLoadStarted(old);
    f.flow.onPlaybackLoadCancelled(old);
    f.flow.onSourceLoadState({ loading: false, loadingKey: sourceB, error: "Old attempt failed", revision: 235 });
    f.flow.onSourceLoadState({ loading: false, loadingKey: null, error: null, revision: 239 });
    assert.equal(f.loading.isLoading.value, true);
    assert.equal(f.loading.loadingUrl.value, sourceB);
    assert.equal(f.loading.loadError.value, "");
    f.flow.onPlaybackLoadPrepared({ ...next, resumePosition: 25 });
    f.flow.onPlaybackLoadPrepared({ ...old, resumePosition: 10 });
    assert.deepEqual(f.flow.pendingResume.value, { url: sourceB, position: 25 });
    assert.equal(f.fileLoaded({ generation: 103, playbackKey: sourceB }), false);
    assert.equal(f.fileLoaded(next), true);
    assert.deepEqual(f.started, [{ url: sourceB, position: 25 }]);
    assert.equal(f.loading.isLoading.value, false);
  } finally { f.dispose(); }
});

test("completed playback cannot be put back into loading by delayed started events or loading snapshots", async () => {
  for (const delayedStart of [false, true]) {
    const f = fixture();
    try {
      const identity = { generation: 105, playbackKey: sourceB };
      const start = { ...identity, requestId: null, revision: 250 };
      if (!delayedStart) f.flow.onPlaybackLoadStarted(start);
      f.flow.onPlaybackLoadPrepared({ ...identity, requestId: null, resumePosition: 30 });
      assert.equal(f.fileLoaded(identity), true);
      assert.equal(f.loading.isLoading.value, false);
      if (delayedStart) f.flow.onPlaybackLoadStarted(start);
      f.flow.onPlaybackLoadStarted({ ...start, revision: 251 });
      f.flow.onSourceLoadState({ loading: true, loadingKey: sourceB, error: null, revision: 252 });
      f.flow.onSourceLoadState({ loading: false, loadingKey: null, error: null, revision: 253 });
      assert.equal(f.loading.isLoading.value, false);
      assert.equal(f.loading.loadError.value, "");
      assert.equal(f.flow.pendingResume.value, null);
      assert.equal(f.player.state.media.isFileLoaded, true);
      assert.deepEqual(f.started, [{ url: sourceB, position: 30 }]);
    } finally { f.dispose(); }
  }
});

test("a known external generation completing while a newer local intent awaits admission cannot retire that intent", async () => {
  const f = fixture();
  try {
    const previous = { generation: 106, playbackKey: sourceB, requestId: null, revision: 260 };
    f.flow.onPlaybackLoadStarted(previous);
    const opening = f.flow.playPath(sourceC);
    await settle();
    f.flow.onPlaybackLoadStarted({ ...previous, revision: 261 });
    f.flow.onPlaybackLoadPrepared({ ...previous, resumePosition: 10 });
    f.flow.onPlaybackLoadCancelled(previous);
    assert.equal(f.player.state.media.url, sourceC);
    assert.equal(f.loading.isLoading.value, true);
    assert.equal(f.loading.loadingUrl.value, sourceC);
    assert.equal(f.flow.pendingResume.value, null);
    const next = { generation: 107, playbackKey: sourceC, requestId: f.loads[0].requestId! };
    f.flow.onPlaybackLoadStarted({ ...next, revision: 270 });
    f.flow.onPlaybackLoadPrepared({ ...next, resumePosition: 15 });
    assert.equal(f.fileLoaded(next), true);
    f.loads[0].resolve(result(sourceC));
    await opening;
    assert.deepEqual(f.started, [{ url: sourceC, position: 15 }]);
    assert.equal(f.loading.loadError.value, "");
  } finally { f.dispose(); }
});

test("an online continuation replaces a failed downloaded playback and keeps its position", () => {
  for (const preparedFirst of [false, true]) {
    const f = fixture();
    try {
      const playbackKey = "https://www.youtube.com/watch?v=abcdefghijk";
      const previous = { generation: 110, playbackKey, requestId: null };
      f.flow.onPlaybackLoadStarted({ ...previous, revision: 310 });
      f.flow.onPlaybackLoadPrepared({ ...previous, resumePosition: 20 });
      assert.equal(f.fileLoaded(previous), true);

      const fallback = { ...previous, generation: 111, continuationOf: previous.generation };
      const start = () => f.flow.onPlaybackLoadStarted({ ...fallback, revision: 320 });
      const prepare = () => f.flow.onPlaybackLoadPrepared({ ...fallback, resumePosition: 25 });
      if (preparedFirst) {
        prepare();
        start();
      } else {
        start();
        prepare();
      }
      assert.equal(f.loading.isLoading.value, true);
      assert.equal(f.loading.loadingUrl.value, playbackKey);
      assert.deepEqual(f.flow.pendingResume.value, { url: playbackKey, position: 25 });
      assert.equal(f.fileLoaded(previous), false);
      assert.equal(f.fileLoaded(fallback), true);
      assert.equal(f.loading.isLoading.value, false);
      assert.equal(f.loading.loadError.value, "");
    } finally { f.dispose(); }
  }
});

test("a prepared-first online continuation reopens loading for the original local request", async () => {
  const f = fixture();
  try {
    const playbackKey = "https://www.youtube.com/watch?v=abcdefghijk";
    const opening = f.flow.playPath(playbackKey);
    await settle();
    const previous = { generation: 114, playbackKey, requestId: f.loads[0].requestId! };
    f.flow.onPlaybackLoadStarted({ ...previous, revision: 350 });
    f.flow.onPlaybackLoadPrepared({ ...previous, resumePosition: 10 });
    assert.equal(f.fileLoaded(previous), true);
    f.loads[0].resolve(result(playbackKey));
    await opening;

    const fallback = { ...previous, generation: 115, continuationOf: previous.generation };
    f.flow.onPlaybackLoadPrepared({ ...fallback, resumePosition: 15 });
    f.flow.onPlaybackLoadStarted({ ...fallback, revision: 360 });
    assert.equal(f.loading.isLoading.value, true);
    assert.equal(f.fileLoaded(previous), false);
    assert.equal(f.fileLoaded(fallback), true);
    assert.deepEqual(f.started.at(-1), { url: playbackKey, position: 15 });
  } finally { f.dispose(); }
});

test("a failed download's online continuation cannot supersede a local open awaiting admission", async () => {
  for (const preparedFirst of [false, true]) {
    const intent = deferred<void>();
    const f = fixture({ onPlaybackIntent: () => intent.promise });
    try {
      const playbackKey = "https://www.youtube.com/watch?v=abcdefghijk";
      const previous = { generation: 112, playbackKey, requestId: null };
      f.flow.onPlaybackLoadStarted({ ...previous, revision: 330 });
      f.flow.onPlaybackLoadPrepared({ ...previous, resumePosition: 10 });
      assert.equal(f.fileLoaded(previous), true);

      const opening = f.flow.playPath(sourceC);
      await settle();
      assert.equal(f.loads.length, 0);
      const fallback = { ...previous, generation: 113, continuationOf: previous.generation };
      const start = () => f.flow.onPlaybackLoadStarted({ ...fallback, revision: 340 });
      const prepare = () => f.flow.onPlaybackLoadPrepared({ ...fallback, resumePosition: 15 });
      if (preparedFirst) {
        prepare();
        start();
      } else {
        start();
        prepare();
      }
      assert.equal(f.fileLoaded(fallback), false);

      intent.resolve();
      await settle();
      assert.equal(f.loads.length, 1);
      assert.equal(f.loads[0].key, sourceC);
      f.loads[0].resolve(result(sourceC));
      await opening;
    } finally { f.dispose(); }
  }
});

test("same-generation canonical started updates replay a newer canonical preparation failure", async () => {
  const f = fixture();
  try {
    const opening = f.flow.playPath(sourceB);
    await settle();
    const requestId = f.loads[0].requestId!;
    f.flow.onPlaybackLoadStarted({ generation: 108, playbackKey: sourceB, requestId, revision: 280 });
    f.flow.onSourceLoadState({ loading: false, loadingKey: sourceC, error: "Canonical source failed", revision: 292 });
    assert.equal(f.loading.loadError.value, "");
    f.flow.onPlaybackLoadStarted({ generation: 108, playbackKey: sourceC, requestId, revision: 291 });
    assert.equal(f.player.state.media.url, sourceC);
    assert.equal(f.loading.isLoading.value, false);
    assert.equal(f.loading.failedUrl.value, sourceC);
    assert.equal(f.loading.loadError.value, "Canonical source failed");
    f.flow.onPlaybackLoadStarted({ generation: 108, playbackKey: sourceB, requestId, revision: 280 });
    assert.equal(f.player.state.media.url, sourceC, "a delayed raw-key start cannot undo a canonical phase update");
    assert.equal(f.loading.failedUrl.value, sourceC);
    f.flow.onPlaybackLoadCancelled({ generation: 108, playbackKey: sourceC, requestId });
    assert.equal(f.loading.loadError.value, "");
    f.loads[0].resolve(supersededResult());
    await opening;
    assert.deepEqual(f.started, []);
  } finally { f.dispose(); }
});

test("an unknown newer external start retires a local confirmation and can be cancelled before prepared", async () => {
  const confirmation = deferred<{ shouldCreate: boolean; name: string }>();
  const f = fixture({ confirmation });
  try {
    const selected = f.flow.openSelectedPaths([sourceB, sourceC]);
    await settle();
    f.preparations[0].resolve(action);
    await settle();
    const external = { generation: 109, playbackKey: sourceA, requestId: "remote-client-42", revision: 300 };
    f.flow.onPlaybackLoadStarted(external);
    f.flow.onSourceLoadState({ loading: false, loadingKey: null, error: null, revision: 301 });
    assert.equal(f.loading.isLoading.value, true);
    f.flow.onPlaybackLoadCancelled(external);
    confirmation.resolve({ shouldCreate: true, name: "Old local selection" });
    await selected;
    assert.equal(f.continuations.length, 0);
    assert.equal(f.loading.isLoading.value, false);
    assert.equal(f.loading.loadError.value, "");
    assert.deepEqual(f.started, []);
  } finally { f.dispose(); }
});
