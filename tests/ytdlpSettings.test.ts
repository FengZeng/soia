import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import ts from "typescript";

const require = createRequire(import.meta.url);
const previousPath = "/previous/yt-dlp";
const discoveredPath = "/default/yt-dlp";
const pathLabel = "SOIA_YTDL_PATH";
const cookiesLabel = "SOIA_YTDL_COOKIES_FROM_BROWSER";

const fixture = async (hasStoredPath = true) => {
  const requests: Array<{ path: string | undefined; cookies: string | undefined; discover: boolean | undefined }> = [];
  const persisted = { path: hasStoredPath ? previousPath : undefined, cookies: "chrome" };
  const runtime: { path: string | null; cookies: string | null } = {
    path: persisted.path ?? discoveredPath, cookies: persisted.cookies,
  };
  const timerCallbacks = new Map<number, () => void>();
  let nextTimerId = 0;
  const previousWindow = globalThis.window;
  globalThis.window = {
    setTimeout: (callback: () => void) => {
      const timerId = ++nextTimerId;
      timerCallbacks.set(timerId, callback);
      return timerId;
    },
    clearTimeout: (timerId: number) => { timerCallbacks.delete(timerId); },
  } as unknown as Window & typeof globalThis;

  const io = {
    applyYtdlSettings: async (requestedPath?: string, cookies?: string, height?: number, codec?: string, discover?: boolean) => {
      requests.push({ path: requestedPath, cookies, discover });
      // Match the Core contract: omitted values reload persistence; explicit empty/Off clear.
      runtime.path = requestedPath === undefined
        ? (persisted.path === "" && discover ? discoveredPath : persisted.path ?? discoveredPath) || null
        : requestedPath || null;
      runtime.cookies = cookies === undefined ? persisted.cookies : cookies === "Off" ? null : cookies || null;
      return {
        ytdlPath: runtime.path,
        ytdlCookiesFromBrowser: runtime.cookies,
        ytdlMaxHeight: height ?? 1080,
        ytdlVideoCodec: codec ?? "Auto",
      };
    },
    applyLoggingSettings: async () => null,
    applyProxySettings: async () => null,
    applyImageDisplayDuration: async () => null,
    applyStreamProxySettings: async () => null,
    openLogDirectory: async () => {},
    saveUiState: async () => {},
  };
  const moduleCache = new Map<string, { exports: unknown }>();
  const loadModule = (file: string): unknown => {
    const cached = moduleCache.get(file);
    if (cached) return cached.exports;
    const module = { exports: {} };
    moduleCache.set(file, module);
    const source = readFileSync(file, "utf8").replaceAll("import.meta.env.DEV", "false");
    const compiled = ts.transpileModule(source, {
      compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.CommonJS },
    });
    const localRequire = (name: string): unknown => {
      if (name === "../useUiStateStore") return io;
      if (name === "../../constants/windowDecorations") return { applyWindowDecorationsFromSettingGroups: async () => {} };
      if (name === "../../i18n") return { getSettingsLocale: () => "en", translateSettingsText: (_locale: string, text: string) => text };
      if (name === "@tauri-apps/plugin-dialog") return { confirm: async () => false, open: async () => null };
      if (name === "@tauri-apps/plugin-process") return { relaunch: async () => {} };
      if (name.startsWith(".")) return loadModule(path.resolve(path.dirname(file), `${name}.ts`));
      return require(name);
    };
    new Function("require", "module", "exports", compiled.outputText)(localRequire, module, module.exports);
    return module.exports;
  };
  const { useGeneralSettingsSection } = loadModule(fileURLToPath(new URL(
    "../src/composables/settings-sections/generalSection.ts", import.meta.url,
  ))) as typeof import("../src/composables/settings-sections/generalSection.ts");
  const section = useGeneralSettingsSection(false);
  await section.loadGeneralSettings([{
    title: "Tools",
    items: [
      ...(hasStoredPath ? [{ label: pathLabel, value: previousPath }] : []),
      { label: cookiesLabel, value: "chrome" },
    ],
  }]);

  return {
    runtime,
    persisted,
    requests,
    setting: (label: string) => {
      const item = section.settingGroups.value.flatMap((group) => group.items).find((item) => item.label === label);
      assert.ok(item, `Missing setting ${label}`);
      return item;
    },
    apply: async () => {
      section.applySectionSideEffects();
      const callbacks = [...timerCallbacks.values()];
      timerCallbacks.clear();
      callbacks.forEach((callback) => callback());
      for (let attempt = 0; attempt < 12; attempt += 1) await Promise.resolve();
    },
    reset: async () => {
      section.resetGeneralSettings();
      for (let attempt = 0; attempt < 12; attempt += 1) await Promise.resolve();
    },
    dispose: () => {
      section.dispose();
      if (previousWindow === undefined) delete (globalThis as { window?: Window }).window;
      else globalThis.window = previousWindow;
    },
  };
};

test("Browser Cookies Off clears runtime cookies before the old persisted value is saved", async () => {
  const f = await fixture();
  try {
    f.setting(cookiesLabel).value = "Off";
    await f.apply();
    assert.equal(f.persisted.cookies, "chrome");
    assert.deepEqual(f.requests.at(-1), { path: previousPath, cookies: "Off", discover: false });
    assert.equal(f.runtime.cookies, null);
    assert.equal(f.setting(cookiesLabel).value, "Off");
  } finally { f.dispose(); }
});

test("an unset executable setting keeps default discovery and fills in the discovered path", async () => {
  const f = await fixture(false);
  try {
    assert.equal(f.persisted.path, undefined);
    assert.equal(f.requests[0].path, undefined);
    assert.equal(f.requests[0].discover, true);
    assert.equal(f.runtime.path, discoveredPath);
    assert.equal(f.setting(pathLabel).value, discoveredPath);
    f.setting(pathLabel).value = "";
    await f.apply();
    assert.equal(f.runtime.path, null);
    f.persisted.path = "";
    await f.reset();
    assert.equal(f.requests.at(-1)?.path, undefined);
    assert.equal(f.requests.at(-1)?.discover, true);
    assert.equal(f.runtime.path, discoveredPath);
    assert.equal(f.setting(pathLabel).value, discoveredPath);
  } finally { f.dispose(); }
});

test("clearing the executable path does not restore it from stale persistence or the apply response", async () => {
  const f = await fixture();
  try {
    f.setting(pathLabel).value = "";
    await f.apply();
    assert.equal(f.persisted.path, previousPath);
    assert.deepEqual(f.requests.at(-1), { path: "", cookies: "chrome", discover: false });
    assert.equal(f.runtime.path, null);
    assert.equal(f.setting(pathLabel).value, "");
  } finally { f.dispose(); }
});
