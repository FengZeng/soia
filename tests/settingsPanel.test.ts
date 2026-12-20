import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { setImmediate as settle } from "node:timers/promises";
import ts from "typescript";
import * as vue from "vue";

const load = (name: string, dependencies: Record<string, unknown>) => {
  const source = readFileSync(new URL(`../src/composables/${name}.ts`, import.meta.url), "utf8");
  const { outputText } = ts.transpileModule(source, {
    compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.CommonJS },
  });
  const exports = {};
  new Function("require", "exports", "window", outputText)(
    (id: string) => dependencies[id] ?? {}, exports, { setTimeout, clearTimeout, dispatchEvent: () => true },
  );
  return exports;
};

const groups = (value: string) => [{ title: "Tools", items: [{ label: "SOIA_LOG_LEVEL", value }] }];
type Groups = ReturnType<typeof groups>;
type State = { settings?: { groups: Groups }; playback?: { volume: number } };

const fixture = () => {
  const loadGate = Promise.withResolvers<void>();
  const saveGate = Promise.withResolvers<void>();
  const writes: State[] = [];
  const loaded: Groups[] = [];
  const invoke = async (name: string, payload: { state: State }) => {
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
          loadGeneralSettings: (stored: Groups) => { loaded.push(structuredClone(stored)); settingGroups.value = stored; },
          toPersistedGroups: () => settingGroups.value,
          applySectionSideEffects: noop, dispose: noop,
        };
      },
      useAudioSettingsSection: () => ({
        settingGroup: vue.ref({ title: "Audio" }), loadAudioSettings: noop, toPersistedAudio: () => ({}),
      }),
      useRenderingSettingsSection: () => ({
        renderingMode: vue.ref("normal"), selectedShaderFiles: vue.ref([]), activeShaderFiles: vue.ref([]),
        loadRenderingSettings: noop, toPersistedRendering: () => ({}), dispose: noop,
      }),
      useAboutSection: () => ({ loadRuntimeVersions: noop }),
      useMediaAssociationSection: () => ({ refreshMediaAssociationStatus: noop }),
      useUpdateSection: () => ({ loadUpdateAvailability: noop, setupUpdateAvailabilityListener: noop, dispose: noop }),
    },
  }) as typeof import("../src/composables/useSettingsPanel.ts");
  const open = () => {
    const scope = vue.effectScope();
    const panel = scope.run(useSettingsPanel)!;
    const dispose = unmounted;
    mounted();
    return { panel, close: () => { scope.stop(); dispose(); } };
  };
  return { open, writes, loaded, store, loadGate, saveGate };
};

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
