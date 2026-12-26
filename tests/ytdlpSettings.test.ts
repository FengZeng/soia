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
const missingPath = "/missing/yt-dlp";
const pathLabel = "SOIA_YTDL_PATH";
const cookiesLabel = "SOIA_YTDL_COOKIES_FROM_BROWSER";
const folderLabel = "SOIA_YOUTUBE_DOWNLOAD_DIR";

type ApplyLoggingSettings = typeof import("../src/composables/useUiStateStore.ts").applyLoggingSettings;

const fixture = async (hasStoredPath = true, applyLoggingSettings: ApplyLoggingSettings = async () => null) => {
  const requests: Array<{ path: string | undefined; cookies: string | undefined }> = [];
  const persisted = { path: hasStoredPath ? previousPath : undefined, cookies: "chrome" };
  const discovery: { path: string | null } = { path: discoveredPath };
  const picker = {
    selection: null as string | null,
    requests: [] as Array<{ directory: boolean; defaultPath?: string }>,
  };
  const storage = {
    fail: false,
    groups: [] as import("../src/composables/settings-sections/generalSection.ts").StoredSettingGroup[],
  };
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
    applyYtdlSettings: async (requestedPath?: string, cookies?: string, height?: number, codec?: string) => {
      requests.push({ path: requestedPath, cookies });
      // Omission reloads persistence. An empty path explicitly requests discovery.
      const selected = requestedPath ?? persisted.path;
      runtime.path = selected === missingPath ? null : selected || discovery.path;
      runtime.cookies = cookies === undefined ? persisted.cookies : cookies === "Off" ? null : cookies || null;
      return {
        ytdlPath: runtime.path,
        ytdlCookiesFromBrowser: runtime.cookies,
        ytdlMaxHeight: height ?? 1080,
        ytdlVideoCodec: codec ?? "Auto",
      };
    },
    applyLoggingSettings,
    applyProxySettings: async () => null,
    applyImageDisplayDuration: async () => null,
    applyStreamProxySettings: async () => null,
    openLogDirectory: async () => {},
    saveUiState: async ({ settings }: { settings: { groups: typeof storage.groups } }) => {
      if (storage.fail) throw new Error("Could not save");
      storage.groups = settings.groups;
    },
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
      if (name === "@tauri-apps/api/path") return { downloadDir: async () => "/home/test/Downloads" };
      if (name === "@tauri-apps/plugin-dialog") return {
        confirm: async () => false,
        open: async (options: typeof picker.requests[number]) => {
          picker.requests.push(options);
          return picker.selection;
        },
      };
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
    section,
    picker,
    storage,
    runtime,
    persisted,
    discovery,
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

test("closing Settings immediately keeps the selected logging level", async () => {
  const levels: string[] = [];
  const f = await fixture(true, async (logLevel = "Info") => {
    levels.push(logLevel);
    return { logLevel, logPath: "/logs/soia.log" };
  });
  try {
    f.setting("SOIA_LOG_LEVEL").value = "Trace";
    f.section.applySectionSideEffects();
  } finally { f.dispose(); }
  await new Promise<void>((resolve) => setImmediate(resolve));
  assert.deepEqual(levels, ["Info", "Trace"]);
});

test("reset refreshes the active log path even when the level is unchanged", async () => {
  let logPath: string | null = "/logs/soia.2.log";
  const f = await fixture(true, async (logLevel = "Info") => ({ logLevel, logPath }));
  try {
    await f.reset();
    assert.equal(f.setting("SOIA_LOG_PATH").value, logPath);
    logPath = null;
    await f.reset();
    assert.equal(f.setting("SOIA_LOG_PATH").value, "");
  } finally { f.dispose(); }
});

test("a delayed logging response cannot replace a newer selection", async () => {
  const levels: string[] = [];
  const gate = Promise.withResolvers<void>();
  const f = await fixture(true, async (logLevel = "Info") => {
    levels.push(logLevel);
    if (logLevel === "Trace") await gate.promise;
    return { logLevel, logPath: "/logs/soia.log" };
  });
  try {
    const level = f.setting("SOIA_LOG_LEVEL");
    level.value = "Trace";
    await f.apply();
    level.value = "Info";
    await f.apply();
    gate.resolve();
    await new Promise<void>((resolve) => setImmediate(resolve));
    assert.equal(level.value, "Info");
    assert.deepEqual(levels, ["Info", "Trace", "Info"]);
  } finally { f.dispose(); }
});

test("playlist downloads default to system Downloads and save folder choices independently of yt-dlp", async () => {
  const f = await fixture();
  try {
    const folder = f.setting(folderLabel);
    assert.equal(folder.value, "");
    assert.equal(f.storage.groups.length, 0);
    f.picker.selection = "/Volumes/Media/视频 下载";
    await f.section.browseForPath(folder);
    assert.equal(f.picker.requests[0].directory, true);
    assert.equal(f.picker.requests[0].defaultPath, "/home/test/Downloads");
    assert.equal(folder.value, f.picker.selection);
    const saved = () => f.storage.groups.find((group) => group.title === "Tools")?.items;
    assert.equal(saved()?.find((item) => item.label === folderLabel)?.value, folder.value);
    assert.equal(saved()?.find((item) => item.label === pathLabel)?.value, previousPath);
    await f.section.loadGeneralSettings(f.storage.groups);
    const reloaded = f.setting(folderLabel);
    assert.equal(reloaded.value, folder.value);
    f.picker.selection = null;
    await f.section.browseForPath(reloaded);
    assert.equal(f.picker.requests[1].defaultPath, folder.value);
    assert.equal(reloaded.value, folder.value);
    await f.section.browseForPath(f.setting(pathLabel));
    assert.equal(f.picker.requests[2].directory, false);
    await f.section.setDownloadFolder(reloaded, "");
    assert.equal(saved()?.find((item) => item.label === folderLabel)?.value, "");
    assert.equal(reloaded.value, "");
  } finally { f.dispose(); }
});

test("a failed download folder save keeps the last working location and allows retry", async () => {
  const f = await fixture();
  try {
    const folder = f.setting(folderLabel);
    assert.equal(folder.type, "path");
    f.storage.fail = true;
    f.picker.selection = "/Volumes/Media";
    await f.section.browseForPath(folder);
    assert.equal(folder.value, "");
    assert.match(folder.validationMessage ?? "", /could not save/i);
    f.storage.fail = false;
    await f.section.browseForPath(folder);
    assert.equal(folder.value, f.picker.selection);
    assert.equal(folder.validationMessage, undefined);
  } finally { f.dispose(); }
});

test("Browser Cookies Off clears runtime cookies before the old persisted value is saved", async () => {
  const f = await fixture();
  try {
    f.setting(cookiesLabel).value = "Off";
    await f.apply();
    assert.equal(f.persisted.cookies, "chrome");
    assert.deepEqual(f.requests.at(-1), { path: previousPath, cookies: "Off" });
    assert.equal(f.runtime.cookies, null);
    assert.equal(f.setting(cookiesLabel).value, "Off");
  } finally { f.dispose(); }
});

test("discovery follows PATH across Settings reloads without saving the detected executable", async () => {
  const f = await fixture(false);
  try {
    assert.equal(f.persisted.path, undefined);
    assert.equal(f.requests[0].path, "");
    assert.equal(f.runtime.path, discoveredPath);
    assert.equal(f.setting(pathLabel).value, "");
    f.setting(pathLabel).value = "  ";
    await f.apply();
    assert.equal(f.setting(pathLabel).value, "");
    const saved = f.section.toPersistedGroups();
    f.persisted.path = saved.flatMap((group) => group.items).find((item) => item.label === pathLabel)?.value;
    assert.equal(f.persisted.path, "");

    f.discovery.path = "/updated/yt-dlp";
    await f.section.loadGeneralSettings(saved);
    assert.equal(f.requests.at(-1)?.path, "");
    assert.equal(f.runtime.path, f.discovery.path);
    assert.equal(f.setting(pathLabel).value, "");
    f.setting(cookiesLabel).value = "Off";
    await f.apply();
    assert.deepEqual(f.requests.at(-1), { path: "", cookies: "Off" });
  } finally { f.dispose(); }
});

test("closing with a final path edit applies it even before the watcher schedules a timer", async () => {
  const f = await fixture();
  f.setting(pathLabel).value = "/new/yt-dlp";
  f.dispose();
  await new Promise<void>((resolve) => setImmediate(resolve));
  assert.equal(f.runtime.path, "/new/yt-dlp");
});

test("reset requests discovery before the previous manual path has been overwritten", async () => {
  const f = await fixture();
  try {
    await f.reset();
    assert.equal(f.persisted.path, previousPath);
    assert.equal(f.requests.at(-1)?.path, "");
    assert.equal(f.runtime.path, discoveredPath);
    assert.equal(f.setting(pathLabel).value, "");
  } finally { f.dispose(); }
});

test("clearing the executable path does not restore it from stale persistence or the apply response", async () => {
  const f = await fixture();
  try {
    f.setting(pathLabel).value = "";
    await f.apply();
    assert.equal(f.persisted.path, previousPath);
    assert.deepEqual(f.requests.at(-1), { path: "", cookies: "chrome" });
    assert.equal(f.runtime.path, discoveredPath);
    assert.equal(f.setting(pathLabel).value, "");
  } finally { f.dispose(); }
});

test("a missing manual executable stays visible with an error until cleared, even if PATH is empty", async () => {
  const f = await fixture();
  try {
    const item = f.setting(pathLabel);
    assert.equal(item.type, "path");
    item.value = missingPath;
    await f.apply();
    assert.equal(f.runtime.path, null);
    assert.equal(item.value, missingPath);
    assert.match(item.validationMessage ?? "", /unavailable/i);

    f.discovery.path = null;
    item.value = "  ";
    const saved = f.section.toPersistedGroups();
    assert.equal(saved.flatMap((group) => group.items).find((entry) => entry.label === pathLabel)?.value, "");
    await f.apply();
    assert.equal(f.requests.at(-1)?.path, "");
    assert.equal(f.runtime.path, null);
    assert.equal(item.value, "");
    assert.equal(item.validationMessage, undefined);
  } finally { f.dispose(); }
});
