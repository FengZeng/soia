import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { isRef } from "vue";
import ts from "typescript";

const tempDir = await mkdtemp(path.join(tmpdir(), "soia-playback-loading-"));
const tempModulePath = path.join(tempDir, "usePlaybackLoadingState.mjs");
const require = createRequire(import.meta.url);
const sourceUrl = "https://media.example/missing.mp4";
const nextUrl = "https://media.example/next.mp4";
const openError = "Failed to open media";
const fallbackError = "The media could not be opened. Check the address and try again.";

const readState = (state) => ({
  isLoading: state.isLoading.value,
  loadingUrl: state.loadingUrl.value,
  loadError: state.loadError.value,
  failedUrl: state.failedUrl.value,
});

try {
  const source = await readFile(
    new URL("../src/composables/usePlaybackLoadingState.ts", import.meta.url),
    "utf8",
  );
  const compiled = ts.transpileModule(source, {
    compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.ES2020 },
  });
  const vueModuleUrl = pathToFileURL(require.resolve("vue")).href;
  await writeFile(
    tempModulePath,
    compiled.outputText.replace(/from ["']vue["']/, `from ${JSON.stringify(vueModuleUrl)}`),
  );
  const { usePlaybackLoadingState } = await import(pathToFileURL(tempModulePath).href);

  {
    const state = usePlaybackLoadingState();
    for (const name of ["isLoading", "loadingUrl", "loadError", "failedUrl"]) {
      assert.equal(isRef(state[name]), true, `${name} must use a real Vue ref`);
    }
    state.beginLoading(sourceUrl);
    assert.equal(state.applySourceLoadState({
      loading: true,
      loadingKey: sourceUrl,
      error: null,
    }, sourceUrl), false);

    // The command can finish before mpv emits file-loaded or a terminal error.
    assert.equal(state.applySourceLoadState({
      loading: false,
      loadingKey: null,
      error: null,
    }, sourceUrl), false);
    assert.deepEqual(readState(state), {
      isLoading: true,
      loadingUrl: sourceUrl,
      loadError: "",
      failedUrl: "",
    }, "accepting a load command must not hide the first-open spinner");

    const failure = { loading: false, loadingKey: sourceUrl, error: openError };
    assert.equal(state.applySourceLoadState(failure, sourceUrl), true);
    assert.deepEqual(readState(state), {
      isLoading: false,
      loadingUrl: "",
      loadError: openError,
      failedUrl: sourceUrl,
    }, "an asynchronous mpv failure must stop loading and retain the retry source");

    state.clearLoadError();
    assert.equal(state.applySourceLoadState({ ...failure }, sourceUrl), false);
    assert.deepEqual(readState(state), {
      isLoading: false,
      loadingUrl: "",
      loadError: "",
      failedUrl: "",
    }, "repeated progress snapshots must not reopen a dismissed failure");

    // Fast failures may arrive without an intervening loading snapshot.
    state.beginLoading(sourceUrl);
    assert.equal(
      state.applySourceLoadState({ ...failure }, sourceUrl),
      true,
      "the same error must be accepted after retrying the same URL",
    );
    assert.equal(state.isLoading.value, false);
    assert.equal(state.loadError.value, openError);
    assert.equal(state.failedUrl.value, sourceUrl);
  }

  {
    const state = usePlaybackLoadingState();
    state.beginLoading(sourceUrl);
    state.applySourceLoadState({
      loading: true,
      loadingKey: sourceUrl,
      error: null,
    }, sourceUrl);
    state.failLoading(sourceUrl, {
      type: "core",
      error: { type: "executionFailed", message: `  ${openError}  ` },
    });
    state.clearLoadError();

    for (const loadingKey of [sourceUrl, null, ""]) {
      assert.equal(state.applySourceLoadState({
        loading: false,
        loadingKey,
        error: `  ${openError}  `,
      }, sourceUrl), false, "a late snapshot must not reopen a dismissed command failure");
      assert.deepEqual(readState(state), {
        isLoading: false,
        loadingUrl: "",
        loadError: "",
        failedUrl: "",
      });
    }
  }

  {
    const state = usePlaybackLoadingState();
    state.beginLoading(sourceUrl);
    assert.equal(state.applySourceLoadState({
      loading: false,
      loadingKey: null,
      error: `  ${openError}  `,
    }, sourceUrl), true);
    assert.equal(state.failedUrl.value, sourceUrl);
    assert.equal(state.loadError.value, openError);
    state.clearLoadError();
    assert.equal(state.applySourceLoadState({
      loading: false,
      loadingKey: null,
      error: openError,
    }, sourceUrl), false, "normalizing a missing key must remain stable after loading ends");
    assert.equal(state.loadError.value, "");
    assert.equal(state.failedUrl.value, "");
  }

  {
    const state = usePlaybackLoadingState();
    state.beginLoading(sourceUrl);
    for (const error of ["   ", "", null]) {
      assert.equal(state.applySourceLoadState({
        loading: false,
        loadingKey: null,
        error,
      }, sourceUrl), false);
      assert.equal(state.isLoading.value, true);
      assert.equal(state.loadingUrl.value, sourceUrl);
      assert.equal(state.loadError.value, "");
    }
  }

  {
    const state = usePlaybackLoadingState();
    state.failLoading(sourceUrl, openError);
    state.beginLoading(nextUrl);
    assert.deepEqual(readState(state), {
      isLoading: true,
      loadingUrl: nextUrl,
      loadError: "",
      failedUrl: "",
    }, "starting another source must clear the previous failure");

    assert.equal(state.applySourceLoadState({
      loading: false,
      loadingKey: sourceUrl,
      error: openError,
    }, nextUrl), false);
    assert.deepEqual(readState(state), {
      isLoading: true,
      loadingUrl: nextUrl,
      loadError: "",
      failedUrl: "",
    }, "a different source's late failure must not clear current loading");

    state.finishLoading();
    assert.equal(state.isLoading.value, false);
    assert.equal(state.loadingUrl.value, "");
    assert.equal(state.loadError.value, "");
  }

  for (const [error, expected] of [
    ["  HTTP 404: not found  ", "HTTP 404: not found"],
    [new Error("  Unsupported media format  "), "Unsupported media format"],
    [{ type: "core", error: { type: "executionFailed", message: "  Access denied  " } }, "Access denied"],
    [{ type: "transport", message: "  Connection refused  " }, "Connection refused"],
    [{ type: "protocol", message: "  Invalid response  " }, "Invalid response"],
    [null, fallbackError],
    [undefined, fallbackError],
    ["", fallbackError],
    ["   ", fallbackError],
    [new Error(""), fallbackError],
    [new Error("   "), fallbackError],
    [{ type: "transport", message: "" }, fallbackError],
    [{ type: "core", error: { type: "executionFailed", message: "   " } }, fallbackError],
  ]) {
    const state = usePlaybackLoadingState();
    state.beginLoading(sourceUrl);
    state.failLoading(sourceUrl, error);
    assert.deepEqual(readState(state), {
      isLoading: false,
      loadingUrl: "",
      loadError: expected,
      failedUrl: sourceUrl,
    }, "command errors must produce readable messages and retain the retry source");
  }

  console.log("Playback loading state checks passed");
} finally {
  await rm(tempDir, { recursive: true, force: true });
}
