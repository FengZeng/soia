import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test, { type TestContext } from "node:test";
import { effectScope, ref } from "vue";
import ts from "typescript";
import type { PlaylistDownloadSettings } from "../src/composables/usePlaylistDownloadSettings.ts";

const require = createRequire(import.meta.url);
const source = readFileSync(new URL("../src/composables/usePlaylistDownloadSettings.ts", import.meta.url), "utf8");
const { outputText } = ts.transpileModule(source, {
  compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.CommonJS },
});

const music = { id: "a", name: "Music" };
const talks = { id: "b", name: "Talks" };
const defaults = { directory: "/Downloads/Music", maxHeight: 1080, videoCodec: "H.264" };
const inherited: PlaylistDownloadSettings = { directory: null, maxHeight: null, videoCodec: null };

const fixture = (context: TestContext) => {
  const calls: Array<{
    name: string;
    args: Record<string, unknown>;
    resolve: (value?: unknown) => void;
    reject: (error: string) => void;
  }> = [];
  const invoke = (name: string, args: Record<string, unknown>) =>
    new Promise((resolve, reject) => calls.push({ name, args, resolve, reject }));
  const module = { exports: {} };
  const loadDependency = (name: string) => {
    if (name === "@tauri-apps/api/core") return { invoke };
    if (name === "@tauri-apps/plugin-dialog") return { open: (args: Record<string, unknown>) => invoke("open", args) };
    if (name === "../i18n") return { getSettingsLocale: () => "en", translateSettingsText: (_: string, text: string) => text };
    return require(name);
  };
  new Function("require", "exports", outputText)(loadDependency, module.exports);
  const { usePlaylistDownloadSettings } = module.exports as typeof import("../src/composables/usePlaylistDownloadSettings.ts");
  const playlist = ref<typeof music | null>(null);
  const scope = effectScope();
  context.after(() => scope.stop());
  const panel = scope.run(() => usePlaylistDownloadSettings(playlist, () => { playlist.value = null; }))!;
  const next = (name: string) => {
    const call = calls.shift();
    assert.ok(call);
    assert.equal(call.name, name);
    return call;
  };
  return { ...panel, playlist, next, calls };
};

test("folder picker and format choices save only explicit overrides for the selected playlist", async (context) => {
  const p = fixture(context);
  p.playlist.value = music;
  const load = p.next("get_playlist_download_settings");
  assert.deepEqual(load.args, { playlistId: music.id, playlistName: music.name });
  load.resolve({ settings: { ...inherited }, defaults });
  await Promise.resolve();
  assert.deepEqual(p.defaults.value, defaults);
  assert.deepEqual(p.draft.value, inherited);
  const choose = p.chooseDirectory();
  const picker = p.next("open");
  assert.deepEqual(picker.args, {
    title: "Select playlist download folder", defaultPath: defaults.directory, directory: true, multiple: false,
  });
  picker.resolve("/Volumes/视频");
  await choose;
  const cancel = p.chooseDirectory();
  const secondPicker = p.next("open");
  assert.equal(secondPicker.args.defaultPath, "/Volumes/视频");
  secondPicker.resolve(null);
  await cancel;
  p.draft.value!.videoCodec = "Auto";
  const save = p.save();
  await p.save();
  const request = p.next("save_playlist_download_settings");
  assert.deepEqual(request.args, {
    playlistId: music.id, settings: { directory: "/Volumes/视频", maxHeight: null, videoCodec: "Auto" },
  });
  request.resolve();
  await save;
  assert.equal(p.playlist.value, null);
  assert.equal(p.calls.length, 0);
});

test("failed loads can retry and save failures preserve the draft", async (context) => {
  const p = fixture(context);
  p.playlist.value = talks;
  p.next("get_playlist_download_settings").reject("load failure");
  await Promise.resolve();
  assert.match(p.error.value, /load download settings/);
  await p.save();
  const retry = p.reload();
  p.next("get_playlist_download_settings").resolve({ settings: { ...inherited, maxHeight: 720 }, defaults });
  await retry;
  assert.equal(p.error.value, "");
  p.draft.value!.maxHeight = null;
  const save = p.save();
  p.next("save_playlist_download_settings").reject("save failure");
  await save;
  assert.match(p.error.value, /save download settings/);
  assert.deepEqual(p.draft.value, inherited);
  const resave = p.save();
  const request = p.next("save_playlist_download_settings");
  assert.deepEqual(request.args, { playlistId: talks.id, settings: inherited });
  request.resolve();
  await resave;
  assert.equal(p.playlist.value, null);
});

test("late load, picker and save results cannot overwrite or close another dialog", async (context) => {
  const p = fixture(context);
  p.playlist.value = music;
  const first = p.next("get_playlist_download_settings");
  p.playlist.value = talks;
  p.next("get_playlist_download_settings").resolve({ settings: { ...inherited, maxHeight: 720 }, defaults });
  first.reject("old load");
  await Promise.resolve();
  assert.equal(p.error.value, "");
  assert.equal(p.draft.value?.maxHeight, 720);
  const choosing = p.chooseDirectory();
  const picker = p.next("open");
  p.playlist.value = null;
  p.playlist.value = talks;
  p.next("get_playlist_download_settings").resolve({ settings: { ...inherited }, defaults });
  picker.resolve("/previous");
  await choosing;
  assert.deepEqual(p.draft.value, inherited);
  const saving = p.save();
  const save = p.next("save_playlist_download_settings");
  p.playlist.value = music;
  save.resolve();
  await saving;
  assert.equal(p.playlist.value?.id, music.id);
  assert.equal(p.loading.value, true);
  p.next("get_playlist_download_settings").resolve({ settings: { ...inherited }, defaults });
  await Promise.resolve();
  assert.equal(p.loading.value, false);
});
