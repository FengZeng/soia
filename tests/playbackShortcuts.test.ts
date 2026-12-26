import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import ts from "typescript";
import { ref } from "vue";

const loadComposable = (name: string, imports: Record<string, unknown>): unknown => {
  const source = readFileSync(new URL(`../src/composables/${name}.ts`, import.meta.url), "utf8");
  const { outputText } = ts.transpileModule(source, {
    compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.CommonJS },
  });
  const module = { exports: {} };
  const localRequire = (dependency: string) => {
    assert.ok(Object.prototype.hasOwnProperty.call(imports, dependency), `Unexpected import: ${dependency}`);
    return imports[dependency];
  };
  new Function("require", "module", "exports", outputText)(localRequire, module, module.exports);
  return module.exports;
};

const { usePlaybackCommands } = loadComposable("usePlaybackCommands", {
  "@tauri-apps/api/core": {},
  "@tauri-apps/plugin-dialog": {},
  "../constants/media": { MEDIA_FILE_EXTENSIONS: [] },
}) as typeof import("../src/composables/usePlaybackCommands.ts");
const { usePlaybackShortcuts } = loadComposable("usePlaybackShortcuts", {
  vue: { onMounted() {}, onUnmounted() {}, ref },
  "../mock/settings": {},
  "./useUiStateStore": {},
}) as typeof import("../src/composables/usePlaybackShortcuts.ts");

const deferred = () => {
  let resolve!: () => void;
  const promise = new Promise<void>((finish) => { resolve = finish; });
  return { promise, resolve };
};

test("arrow keys respect the same seek capability as the timeline", async () => {
  const canSeek = ref(false);
  const seeks: number[] = [];
  const player = {
    canSeek,
    state: {
      media: { isFileLoaded: true, isLivePlayback: true },
      playback: { duration: 900, volume: 100 },
      window: { isFullscreen: false },
    },
    togglePlayPause: async () => {},
    setVolume: async () => {},
    seekRelative: async (seconds: number) => { seeks.push(seconds); },
  };
  const { onKeydown } = usePlaybackShortcuts(player, async () => {}, async () => {}, () => {});
  const left = { code: "ArrowLeft", preventDefault() {} } as KeyboardEvent;
  await onKeydown(left);
  assert.deepEqual(seeks, []);
  canSeek.value = true;
  await onKeydown(left);
  assert.deepEqual(seeks, [-5]);
});

test("Escape during a pending fullscreen exit does not reenter fullscreen", async () => {
  const state = {
    media: { url: "video.mp4", isFileLoaded: true, isLivePlayback: false },
    playback: { isPlaying: true, volume: 100, duration: 60 },
    window: { isFullscreen: true },
  };
  let nativeFullscreen = true;
  const fullscreenRequests: boolean[] = [];
  const exitStarted = deferred();
  const completeExit = deferred();
  const commands = usePlaybackCommands(state, {
    isFullscreen: async () => nativeFullscreen,
    maximize: async () => {},
    setFullscreen: async (fullscreen) => {
      fullscreenRequests.push(fullscreen);
      if (!fullscreen) {
        exitStarted.resolve();
        await completeExit.promise;
      }
      nativeFullscreen = fullscreen;
    },
  }, { execute: async () => assert.fail("Unexpected playback command") });
  const { onKeydown } = usePlaybackShortcuts(
    { state, canSeek: ref(true), ...commands }, commands.toggleFullscreen, commands.exitFullscreen, () => {},
  );

  const automaticExit = commands.exitFullscreen();
  await exitStarted.promise;
  let prevented = false;
  const escape = onKeydown({ code: "Escape", preventDefault: () => { prevented = true; } } as KeyboardEvent);
  completeExit.resolve();
  await Promise.all([automaticExit, escape]);

  assert.equal(prevented, true);
  assert.deepEqual(fullscreenRequests, [false]);
  assert.equal(state.window.isFullscreen, false);
});
