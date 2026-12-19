import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import ts from "typescript";
import type { PlaylistDeletionPreview } from "../src/core-client/tauriPlaylistClient.ts";

const require = createRequire(import.meta.url);
const source = readFileSync(new URL("../src/composables/usePlaylistDeletion.ts", import.meta.url), "utf8");
const { outputText } = ts.transpileModule(source, {
  compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.CommonJS },
});

const preview = { removable: 1, shared: 0, unavailable: 0, bytes: 1234, token: "first" };

const fixture = () => {
  const playlist = { id: "a", name: "Music", coreRevision: 7, entryCount: 50, entries: [], createdAt: 0 };
  const previews: Array<ReturnType<typeof Promise.withResolvers<PlaylistDeletionPreview | null>>> = [];
  const calls: Array<[string, number, string | null]> = [];
  const forgotten: string[] = [];
  const deletes: Array<ReturnType<typeof Promise.withResolvers<number>>> = [];
  const previewDeletion = () => {
    const pending = Promise.withResolvers<PlaylistDeletionPreview | null>();
    previews.push(pending);
    return pending.promise;
  };
  const module = { exports: {} };
  const loadDependency = (name: string) => {
    if (name === "../core-client/tauriPlaylistClient") return { tauriPlaylistClient: { previewDeletion } };
    if (name === "../types/playlist") return { FAVORITES_PLAYLIST_ID: "favorites" };
    return require(name);
  };
  new Function("require", "exports", outputText)(loadDependency, module.exports);
  const { usePlaylistDeletion } = module.exports as typeof import("../src/composables/usePlaylistDeletion.ts");
  const panel = usePlaylistDeletion({
    findPlaylistById: (id) => id === "missing" ? null : { ...playlist, id },
    hasPendingDownloads: (id) => id === "a",
    forgetPlaylist: (id) => forgotten.push(id),
    deletePlaylist: (...args) => {
      calls.push(args);
      const pending = Promise.withResolvers<number>();
      deletes.push(pending);
      return pending.promise;
    },
  });
  return { ...panel, previews, calls, forgotten, playlist, deletes };
};

test("opening and dismissing never deletes, and an old preview cannot authorize another playlist", async () => {
  const p = fixture();
  p.request("favorites");
  p.request("missing");
  assert.equal(p.previews.length, 0);
  const first = p.request("a");
  assert.deepEqual(p.state.target, { id: "a", name: "Music", revision: 7, pending: true, entryCount: 50 });
  p.close();
  const second = p.request("b");
  p.previews[0].resolve(preview);
  await first;
  assert.equal(p.state.loading, true);
  assert.equal(p.state.preview, null);
  await p.confirm(true);
  p.previews[1].resolve(null);
  await second;
  await p.confirm(true);
  assert.equal(p.calls.length, 0);
  p.close();
  assert.equal(p.state.target, null);
});

test("list-only deletion works while checking files and ignores double submits", async () => {
  const p = fixture();
  const opening = p.request("a");
  const deleting = p.confirm(false);
  p.close();
  await p.confirm(false);
  p.previews[0].resolve(preview);
  await opening;
  assert.deepEqual(p.calls, [["a", 7, null]]);
  assert.equal(p.state.saving, true);
  assert.deepEqual(p.forgotten, []);
  p.deletes[0].resolve(0);
  await deleting;
  assert.equal(p.state.target, null);
  assert.deepEqual(p.forgotten, ["a"]);
});

test("a failed preview offers retry or playlist-only deletion", async () => {
  const p = fixture();
  const opening = p.request("a");
  p.previews[0].reject(new Error("offline"));
  await opening;
  assert.equal(p.state.previewFailed, true);
  await p.confirm(true);
  assert.equal(p.calls.length, 0);
  const retry = p.reload();
  p.previews[1].resolve(preview);
  await retry;
  assert.equal(p.state.previewFailed, false);
  const deleting = p.confirm(false);
  assert.deepEqual(p.calls, [["a", 7, null]]);
  p.deletes[0].resolve(0);
  await deleting;
});

test("a conflict refreshes the target and preview, partial cleanup never retries the playlist deletion", async () => {
  const p = fixture();
  const opening = p.request("a");
  p.previews[0].resolve(preview);
  await opening;
  p.playlist.coreRevision += 1;
  const first = p.confirm(true);
  assert.deepEqual(p.calls, [["a", 7, "first"]]);
  p.deletes[0].reject(new Error("stale revision"));
  await Promise.resolve();
  assert.deepEqual(p.forgotten, []);
  assert.equal(p.state.deleteFailed, true);
  assert.equal(p.state.preview, null);
  assert.equal(p.state.target?.revision, 8);
  p.previews[1].resolve({ ...preview, token: "second" });
  await first;
  const retry = p.confirm(true);
  assert.deepEqual(p.calls[1], ["a", 8, "second"]);
  p.deletes[1].resolve(1);
  await retry;
  assert.equal(p.state.failedCount, 1);
  assert.deepEqual(p.forgotten, ["a"]);
  await p.confirm(true);
  assert.equal(p.calls.length, 2);
  p.close();
  assert.equal(p.state.failedCount, 0);
});
