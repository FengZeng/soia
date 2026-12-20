import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { isRef } from "vue";
import ts from "typescript";

const require = createRequire(import.meta.url);
const composablePath = fileURLToPath(new URL("../src/composables/useAudioEffects.ts", import.meta.url));
const parameterKeys = ["surroundDepth", "ambience", "clarity", "bassBoost", "dynamicBoost"];
const clone = (value) => value == null ? value : JSON.parse(JSON.stringify(value));
const parameters = (state) => Object.fromEntries(parameterKeys.map((key) => [key, state[key]]));
const deferred = () => {
  let resolve;
  const promise = new Promise((yes) => { resolve = yes; });
  return { promise, resolve };
};
const settle = async () => {
  for (let turn = 0; turn < 30; turn += 1) await Promise.resolve();
};

const fixture = ({ storage = { value: null }, deferLoad = false } = {}) => {
  const load = deferLoad ? deferred() : null;
  const calls = [];
  const writes = [];
  const timers = new Map();
  const mpvGates = [];
  const saveGates = [];
  let clock = 0;
  let timerId = 0;
  let activeFilter = null;
  const setTimeout = (callback, delay = 0) => {
    const id = ++timerId;
    timers.set(id, { callback, due: clock + delay });
    return id;
  };
  const clearTimeout = (id) => { timers.delete(id); };
  const invoke = async (command, payload) => {
    calls.push({ command, payload: clone(payload) });
    if (command === "load_ui_state") {
      if (load) await load.promise;
      return clone(storage.value);
    }
    if (command === "save_ui_state") {
      const patch = clone(payload.state);
      const gate = saveGates.shift();
      if (gate) await gate.promise;
      storage.value = {
        ...storage.value,
        ...patch,
        audioEffects: { ...storage.value?.audioEffects, ...patch.audioEffects },
      };
      writes.push(patch);
      return;
    }
    assert.equal(command, "mpv_run_command", "the fixture must not invoke native IO");
    const gate = mpvGates.shift();
    if (gate) await gate.promise;
    const [kind, operation, filter] = payload.args;
    assert.equal(kind, "af");
    if (operation === "add") activeFilter = filter;
    else {
      assert.equal(operation, "remove");
      assert.equal(filter, "@soia_audio_effects");
      activeFilter = null;
    }
  };
  const modules = new Map();
  const loadModule = (file) => {
    if (modules.has(file)) return modules.get(file).exports;
    const module = { exports: {} };
    modules.set(file, module);
    const compiled = ts.transpileModule(readFileSync(file, "utf8"), {
      compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.CommonJS },
    });
    const localRequire = (name) => {
      if (name === "@tauri-apps/api/core") return { invoke };
      if (name.startsWith(".")) return loadModule(path.resolve(path.dirname(file), `${name}.ts`));
      return require(name);
    };
    new Function("require", "module", "exports", "window", "setTimeout", "clearTimeout", compiled.outputText)(
      localRequire, module, module.exports, { setTimeout, clearTimeout }, setTimeout, clearTimeout,
    );
    return module.exports;
  };
  const { useAudioEffects } = loadModule(composablePath);
  const api = useAudioEffects();
  return {
    api, storage, calls, writes,
    state: () => clone(api.audioEffectsState.value),
    filter: () => activeFilter,
    resolveLoad: () => { assert.ok(load); load.resolve(); },
    holdNextMpv: () => { const gate = deferred(); mpvGates.push(gate); return gate; },
    holdNextSave: () => { const gate = deferred(); saveGates.push(gate); return gate; },
    advance: async (duration) => {
      const target = clock + duration;
      await settle();
      while (true) {
        const next = [...timers.entries()].filter(([, timer]) => timer.due <= target)
          .sort((left, right) => left[1].due - right[1].due || left[0] - right[0])[0];
        if (!next) break;
        const [id, timer] = next;
        clock = timer.due;
        timers.delete(id);
        timer.callback();
        await settle();
      }
      clock = target;
      await settle();
    },
  };
};

const checks = [
  ["idle and Off never remove an absent filter, and active effects survive route rebuilds", async () => {
    const f = fixture();
    const operations = () => f.calls.filter(({ command }) => command === "mpv_run_command")
      .map(({ payload }) => payload.args[1]);
    await f.api.setSuspended(true);
    await f.api.setSuspended(false);
    f.api.bindAudioEffectsForMedia("/A.mp4");
    await f.api.reapplyEffects();
    assert.deepEqual(operations(), []);

    await f.api.setPreset("music");
    await f.advance(80);
    await f.api.reapplyEffects();
    assert.deepEqual(operations(), ["add", "add"]);
    await f.api.setSuspended(true);
    await f.api.reapplyEffects();
    assert.deepEqual(operations(), ["add", "add", "remove"]);
    await f.api.setSuspended(false);
    f.api.bindAudioEffectsForMedia("/B.mp4");
    await f.api.reapplyEffects();
    assert.deepEqual(operations(), ["add", "add", "remove", "add", "remove"]);
    assert.equal(f.filter(), null);
  }],
  ["default and legacy state use Off consistently", async () => {
    const f = fixture();
    assert.ok(isRef(f.api.audioEffectsState));
    assert.ok(isRef(f.api.globalAudioEffectsEnabled));
    assert.equal("setEnabled" in f.api, false);
    f.api.bindAudioEffectsForMedia("/A.mp4");
    assert.equal(f.state().preset, "off", "media binding must be synchronous");
    assert.equal(f.state().enabled, false);
    await f.api.reapplyEffects();
    assert.equal(f.filter(), null);
    assert.equal(f.writes.length, 0, "local effects must not be persisted globally");

    for (const legacy of [{ enabled: false, preset: "music" }, { enabled: true, preset: "off" }]) {
      const restored = fixture({ storage: { value: { audioEffects: {
        globalEnabled: true, ...legacy, bassBoost: 77,
      } } } });
      restored.api.bindAudioEffectsForMedia("/legacy.mp4");
      await restored.api.reapplyEffects();
      assert.equal(restored.state().preset, "off");
      assert.equal(restored.state().enabled, false);
      assert.equal(restored.state().bassBoost, 77);
      assert.equal(restored.filter(), null);
    }
  }],
  ["Off preserves parameters and Custom restores them", async () => {
    const f = fixture();
    f.api.bindAudioEffectsForMedia("/A.mp4");
    await f.api.reapplyEffects();
    await f.api.setPreset("music");
    await f.api.setParameter("bassBoost", 73);
    await f.api.setParameter("ambience", 11);
    const saved = parameters(f.state());
    await f.api.setPreset("off");
    await f.advance(80);
    assert.equal(f.state().enabled, false);
    assert.deepEqual(parameters(f.state()), saved);
    assert.equal(f.filter(), null);
    await f.api.setPreset("custom");
    await f.advance(80);
    assert.equal(f.state().enabled, true);
    assert.deepEqual(parameters(f.state()), saved);
    assert.ok(f.filter()?.startsWith("@soia_audio_effects:"));
  }],
  ["Global promotes the current configuration and disables without a jump", async () => {
    const f = fixture();
    f.api.bindAudioEffectsForMedia("/A.mp4");
    await f.api.setPreset("movies");
    await f.api.setParameter("bassBoost", 71);
    const localA = f.state();
    await f.api.setGlobalAudioEffectsEnabled(true);
    assert.deepEqual(f.state(), localA);
    assert.equal(f.api.globalAudioEffectsEnabled.value, true);
    assert.equal(f.storage.value.audioEffects.globalEnabled, true);
    f.api.bindAudioEffectsForMedia("/B.mp4");
    assert.deepEqual(f.state(), localA, "Global must apply across media");
    await f.api.setPreset("gaming");
    await f.api.setParameter("clarity", 91);
    const global = f.state();
    await f.api.setGlobalAudioEffectsEnabled(false);
    assert.deepEqual(f.state(), global, "disabling Global keeps this media's complete configuration");
    f.api.bindAudioEffectsForMedia("/A.mp4");
    assert.deepEqual(f.state(), localA, "the earlier local configuration remains isolated");
    f.api.bindAudioEffectsForMedia("/C.mp4");
    assert.equal(f.state().preset, "off", "new local media must not inherit disabled Global effects");
    f.api.bindAudioEffectsForMedia("/B.mp4");
    assert.deepEqual(f.state(), global, "the media where Global was disabled remembers its copy");
  }],
  ["Global can promote Off and restore Off with parameters after restart", async () => {
    const storage = { value: { audioEffects: { globalEnabled: false, enabled: true, preset: "gaming", bassBoost: 99 } } };
    const f = fixture({ storage });
    f.api.bindAudioEffectsForMedia("/A.mp4");
    await f.api.setPreset("music");
    await f.api.setParameter("bassBoost", 63);
    await f.api.setPreset("off");
    const off = f.state();
    await f.api.setGlobalAudioEffectsEnabled(true);
    assert.deepEqual(f.state(), off, "enabling Global must promote local Off rather than an old global preset");
    f.api.bindAudioEffectsForMedia("/B.mp4");
    assert.deepEqual(f.state(), off);
    await f.api.setPreset("custom");
    await f.api.setParameter("clarity", 82);
    await f.api.setPreset("off");
    await f.advance(350);
    const persistedOff = f.state();
    assert.equal(storage.value.audioEffects.globalEnabled, true);
    assert.equal(storage.value.audioEffects.preset, "off");
    const restarted = fixture({ storage });
    restarted.api.bindAudioEffectsForMedia("/after-restart.mp4");
    await restarted.api.reapplyEffects();
    assert.equal(restarted.api.globalAudioEffectsEnabled.value, true);
    assert.deepEqual(restarted.state(), persistedOff);
    assert.equal(restarted.filter(), null);
    await restarted.api.setPreset("custom");
    assert.deepEqual(parameters(restarted.state()), parameters(persistedOff));
  }],
  ["initialization cannot write a stale local edit into a newly bound media", async () => {
    const f = fixture({ deferLoad: true });
    f.api.bindAudioEffectsForMedia("/A.mp4");
    const oldEdit = f.api.setPreset("movies");
    const oldApply = f.api.reapplyEffects();
    f.api.bindAudioEffectsForMedia("/B.mp4");
    assert.equal(f.state().preset, "off");
    f.resolveLoad();
    await Promise.all([oldEdit, oldApply]);
    assert.equal(f.state().preset, "off");
    assert.equal(f.filter(), null);
    await f.api.setPreset("music");
    const localB = f.state();
    f.api.bindAudioEffectsForMedia("/A.mp4");
    f.api.bindAudioEffectsForMedia("/B.mp4");
    assert.deepEqual(f.state(), localB);

    const unchanged = fixture({ deferLoad: true });
    unchanged.api.bindAudioEffectsForMedia("/A.mp4");
    const edit = unchanged.api.setPreset("movies");
    unchanged.resolveLoad();
    await edit;
    assert.equal(unchanged.state().preset, "movies", "initialization must not discard the current local edit");

    const global = fixture({ deferLoad: true, storage: { value: { audioEffects: {
      globalEnabled: true, enabled: true, preset: "custom", bassBoost: 20,
    } } } });
    global.api.bindAudioEffectsForMedia("/A.mp4");
    const globalEdit = global.api.setParameter("bassBoost", 81);
    global.api.bindAudioEffectsForMedia("/B.mp4");
    global.resolveLoad();
    await globalEdit;
    assert.equal(global.state().bassBoost, 81, "a global edit remains valid across media bindings");
  }],
  ["rapid media changes apply the latest state after queued native commands", async () => {
    const f = fixture();
    f.api.bindAudioEffectsForMedia("/A.mp4");
    await f.api.reapplyEffects();
    await f.api.setPreset("movies");
    f.api.bindAudioEffectsForMedia("/B.mp4");
    await f.advance(80);
    assert.equal(f.filter(), null, "A's pending timer must not enable effects for B");
    await f.api.setPreset("music");
    const oldCommand = f.holdNextMpv();
    await f.advance(80);
    f.api.bindAudioEffectsForMedia("/C.mp4");
    const latestApply = f.api.reapplyEffects();
    await settle();
    oldCommand.resolve();
    await latestApply;
    assert.equal(f.filter(), null, "the previous native apply must not finish after the latest removal");
    assert.equal(f.state().preset, "off");
  }],
  ["rapid Global Off changes persist in command order", async () => {
    const f = fixture();
    f.api.bindAudioEffectsForMedia("/A.mp4");
    await f.api.setPreset("movies");
    const oldSave = f.holdNextSave();
    const enabling = f.api.setGlobalAudioEffectsEnabled(true);
    await settle();
    assert.equal(f.api.globalAudioEffectsEnabled.value, true);
    await f.api.setPreset("off");
    oldSave.resolve();
    await enabling;
    await f.advance(350);
    assert.equal(f.storage.value.audioEffects.globalEnabled, true);
    assert.equal(f.storage.value.audioEffects.enabled, false);
    assert.equal(f.storage.value.audioEffects.preset, "off");
    const restarted = fixture({ storage: f.storage });
    await restarted.api.reapplyEffects();
    assert.equal(restarted.state().preset, "off");
  }],
  ["suspension removes the filter while preserving configuration and Global", async () => {
    const f = fixture();
    f.api.bindAudioEffectsForMedia("/A.mp4");
    await f.api.setPreset("movies");
    await f.api.setGlobalAudioEffectsEnabled(true);
    const before = f.state();
    assert.ok(f.filter());
    const writes = f.writes.length;
    await f.api.setSuspended(true);
    assert.equal(f.filter(), null);
    assert.deepEqual(f.state(), before);
    assert.equal(f.api.globalAudioEffectsEnabled.value, true);
    assert.equal(f.writes.length, writes, "suspension must not rewrite persisted preferences");
    f.api.bindAudioEffectsForMedia("/B.mp4");
    await f.api.reapplyEffects();
    assert.equal(f.filter(), null);
    assert.deepEqual(f.state(), before);
    await f.api.setSuspended(false);
    assert.ok(f.filter());
    assert.deepEqual(f.state(), before);
  }],
];

for (const [name, run] of checks) {
  try {
    await run();
  } catch (error) {
    throw new Error(`Audio effects check failed: ${name}`, { cause: error });
  }
}
console.log(`Audio effects checks passed (${checks.length} scenarios)`);
