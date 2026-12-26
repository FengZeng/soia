import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { setImmediate as settle } from "node:timers/promises";
import ts from "typescript";
import * as vue from "vue";

const load = (name: string, dependencies: Record<string, unknown>, reload = () => {}) => {
  const source = readFileSync(new URL(`../src/composables/${name}.ts`, import.meta.url), "utf8");
  const { outputText } = ts.transpileModule(source, {
    compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.CommonJS },
  });
  const exports = {};
  new Function("require", "exports", "window", outputText)(
    (id: string) => dependencies[id] ?? {}, exports, { setTimeout, clearTimeout, dispatchEvent: () => true, location: { reload } },
  );
  return exports;
};

const groups = (value: string) => [{ title: "Tools", items: [{ label: "SOIA_LOG_LEVEL", value }] }];
type Groups = ReturnType<typeof groups>;
type State = { settings?: { groups: Groups }; playback?: { volume: number } };

const fixture = (resetStatus = "complete", restartFails = false) => {
  const loadGate = Promise.withResolvers<void>();
  const saveGate = Promise.withResolvers<void>();
  const writes: State[] = [];
  const loaded: Groups[] = [];
  const resetEvents: string[] = [];
  const invoke = async (name: string, payload: { state: State }) => {
    if (name === "factory_reset") {
      resetEvents.push("reset");
      if (resetStatus === "error") throw new Error("storage unavailable");
      return resetStatus;
    }
    if (name === "load_ui_state") {
      await loadGate.promise;
      return { settings: { groups: groups("Debug") } };
    }
    assert.equal(name, "save_ui_state");
    writes.push(payload.state);
    if (payload.state.settings) await saveGate.promise;
  };
  const store = load("useUiStateStore", {
    "@tauri-apps/api/core": { invoke },
  }) as typeof import("../src/composables/useUiStateStore.ts");
  const noop = () => {};
  let mounted: () => void;
  let unmounted: () => void;
  const { useSettingsPanel } = load("useSettingsPanel", {
    "@tauri-apps/plugin-dialog": {
      confirm: async () => true,
      message: async (text: string) => { resetEvents.push(text); },
    },
    "@tauri-apps/plugin-process": { relaunch: async () => {
      resetEvents.push("relaunch");
      if (restartFails) throw new Error("restart unavailable");
    } },
    "../i18n": { getSettingsLocale: () => "en", translateSettingsText: (_: string, text: string) => text },
    vue: {
      ...vue,
      onMounted: (cb: () => void) => { mounted = cb; },
      onUnmounted: (cb: () => void) => { unmounted = cb; },
    },
    "./useUiStateStore": store,
    "./settings-sections": {
      useGeneralSettingsSection: () => {
        const settingGroups = vue.ref(groups("Info"));
        return {
          settingGroups,
          loadGeneralSettings: (stored = groups("Info")) => { loaded.push(structuredClone(stored)); settingGroups.value = stored; },
          toPersistedGroups: () => settingGroups.value,
          applySectionSideEffects: noop, dispose: noop,
        };
      },
      useAudioSettingsSection: () => ({
        settingGroup: vue.ref({ title: "Audio" }), loadAudioSettings: noop, toPersistedAudio: () => ({}),
        resetAudioSettings: () => resetEvents.push("audio defaults"), applySectionSideEffects: noop,
      }),
      useRenderingSettingsSection: () => ({
        renderingMode: vue.ref("normal"), selectedShaderFiles: vue.ref([]), activeShaderFiles: vue.ref([]),
        loadRenderingSettings: noop, toPersistedRendering: () => ({}), dispose: noop,
      }),
      useAboutSection: () => ({ loadRuntimeVersions: noop }),
      useMediaAssociationSection: () => ({ refreshMediaAssociationStatus: noop }),
      useUpdateSection: () => ({ loadUpdateAvailability: noop, setupUpdateAvailabilityListener: noop, dispose: noop }),
    },
  }, () => resetEvents.push("reload")) as typeof import("../src/composables/useSettingsPanel.ts");
  const open = (mobile = false) => {
    const scope = vue.effectScope();
    const panel = scope.run(() => useSettingsPanel(mobile))!;
    const dispose = unmounted;
    mounted();
    return { panel, close: () => { scope.stop(); dispose(); } };
  };
  return { open, writes, loaded, store, loadGate, saveGate, resetEvents };
};

test("factory reset warns about resolver cleanup before restart and never saves old settings on close", async () => {
  for (const [status, warning] of [
    ["complete", null],
    ["resolverCleanupIncomplete", /access tokens may remain/],
    ["resolverResetFailed", /YtResolver settings and access tokens/],
  ] as const) {
    const f = fixture(status);
    f.loadGate.resolve();
    const settings = f.open();
    await settle();
    settings.panel.settingGroups.value[0].items[0].value = "Trace";
    await vue.nextTick();
    await settings.panel.factoryReset();
    settings.close();
    await settle();
    assert.equal(f.resetEvents[0], "reset");
    if (warning) assert.match(f.resetEvents[1], warning);
    assert.equal(f.resetEvents[warning ? 2 : 1], "relaunch");
    assert.deepEqual(f.writes, []);
  }
});

test("mobile reset reloads defaults without invoking restart or writing the old snapshot", async () => {
  const f = fixture();
  f.loadGate.resolve();
  const settings = f.open(true);
  await settle();
  settings.panel.settingGroups.value[0].items[0].value = "Trace";
  await vue.nextTick();
  await settings.panel.factoryReset();
  assert.deepEqual(f.resetEvents, ["reset", "audio defaults", "reload"]);
  assert.deepEqual(f.loaded, [groups("Debug"), groups("Info")]);
  settings.close();
  await f.store.saveUiState({ settings: { groups: groups("Trace") } });
  await f.store.saveUiState({ playback: { volume: 55 } });
  assert.deepEqual(f.writes, []);
});

test("factory reset drains existing writes and ignores late saves from the outgoing WebView", async () => {
  const gate = Promise.withResolvers<void>();
  const events: string[] = [];
  const store = load("useUiStateStore", {
    "@tauri-apps/api/core": { invoke: async (name: string) => {
      events.push(name);
      if (name === "save_ui_state") await gate.promise;
      return "complete";
    } },
  }) as typeof import("../src/composables/useUiStateStore.ts");
  const previous = store.saveUiState({ playback: { volume: 45 } });
  const reset = store.factoryReset();
  await settle();
  assert.deepEqual(events, ["save_ui_state"]);
  await store.saveUiState({ settings: { groups: groups("Debug") } });
  gate.resolve();
  await Promise.all([previous, reset]);
  assert.deepEqual(events, ["save_ui_state", "factory_reset"]);
});

test("desktop restart failure after a successful reset still discards the old settings", async () => {
  const f = fixture("complete", true);
  f.loadGate.resolve();
  const settings = f.open();
  await settle();
  await settings.panel.factoryReset();
  assert.deepEqual(f.resetEvents.slice(0, 2), ["reset", "relaunch"]);
  assert.match(f.resetEvents[2], /Reset complete/);
  assert.equal(f.resetEvents.at(-1), "reload");
  settings.close();
  await settle();
  assert.deepEqual(f.writes, []);
});

test("a rejected reset restores saving and leaves the running settings intact", async () => {
  const f = fixture("error");
  f.loadGate.resolve();
  f.saveGate.resolve();
  const settings = f.open(true);
  await settle();
  await settings.panel.factoryReset();
  assert.equal(settings.panel.isFactoryResetInProgress.value, false);
  assert.deepEqual(f.resetEvents, ["reset", "Could not complete factory reset."]);
  settings.close();
  await settle();
  assert.deepEqual(f.writes[0].settings?.groups, groups("Debug"));
});

test("closing before settings load never saves defaults or applies the abandoned load", async () => {
  const f = fixture();
  const first = f.open();
  await settle();
  first.close();
  f.loadGate.resolve();
  await settle();
  assert.deepEqual(f.writes, []);
  assert.deepEqual(f.loaded, []);
});

test("reopening waits for the last settings save without delaying unrelated UI patches", async () => {
  const f = fixture();
  f.loadGate.resolve();
  const first = f.open();
  await settle();
  assert.equal(first.panel.isLoading.value, false);
  first.panel.settingGroups.value[0].items[0].value = "Trace";
  await vue.nextTick();
  first.close();
  const second = f.open();
  await f.store.saveUiState({ playback: { volume: 55 } });
  await settle();
  assert.equal(second.panel.isLoading.value, true);
  assert.deepEqual(f.writes.find((state) => state.settings)?.settings?.groups, groups("Trace"));
  assert.deepEqual(f.writes.find((state) => state.playback)?.playback, { volume: 55 });
  f.saveGate.resolve();
  await settle();
  assert.equal(second.panel.isLoading.value, false);
  assert.deepEqual(f.loaded, [groups("Debug"), groups("Trace")]);
  second.close();
});
