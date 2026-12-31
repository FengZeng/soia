import assert from "node:assert/strict";
import test, { type TestContext } from "node:test";
import { setImmediate as settle } from "node:timers/promises";
import * as vue from "vue";
import { load, source } from "./vueRenderer.ts";
import type { SeekPreviewSource } from "../src/types/events.ts";

function fixture(t: TestContext, options: Partial<SeekPreviewSource> = {}, initialRatio: number | null = null) {
  t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
  const requests: string[] = [];
  const reads: PromiseWithResolvers<ArrayBuffer>[] = [];
  const invoke = (name: string, { generation, tier, index }: { generation: number; tier: string; index: number }) => {
    assert.equal(name, "get_seek_preview_sheet");
    assert.equal(generation, 7);
    requests.push(`${tier}:${index}`);
    const read = Promise.withResolvers<ArrayBuffer>();
    reads.push(read);
    return read.promise;
  };
  const { useSeekPreview } = load(source("composables/useSeekPreview.ts"), {
    vue, "@tauri-apps/api/core": { invoke },
  }) as typeof import("../src/composables/useSeekPreview.ts");
  const previousImage = globalThis.Image;
  let dimensions = [800, 450];
  Object.assign(globalThis, { Image: class {
    naturalWidth = dimensions[0];
    naturalHeight = dimensions[1];
    async decode() {}
  } });
  const ratio = vue.ref(initialRatio);
  const duration = vue.ref(100);
  const scope = vue.effectScope();
  const grid = { generation: 7, columns: 5, rows: 5, width: 160, height: 90, frameCount: 103, ...options };
  const tile = scope.run(() => useSeekPreview(grid, () => ratio.value, () => duration.value))!;
  t.after(() => {
    scope.stop();
    if (previousImage) globalThis.Image = previousImage;
    else Reflect.deleteProperty(globalThis, "Image");
  });
  async function hover(value: number | null, delay = 0) {
    ratio.value = value;
    await vue.nextTick();
    t.mock.timers.tick(delay);
    await settle();
  }
  return {
    requests, reads, tile, scope, duration, hover,
    move(frame: number | null, delay = 500) {
      return hover(frame === null ? null : frame / grid.frameCount, delay);
    },
    async resolve(request: number, width: number, height: number) {
      dimensions = [width, height];
      reads[request].resolve(new ArrayBuffer(1));
      await settle();
    },
  };
}

const overview = { width: 48, height: 27, rows: 10, columns: 10, frameCount: 100 };
const medium = { width: 79, height: 45, rows: 10, columns: 10, frameCount: 203 };
const bilibili = {
  rows: 2, columns: 3, frameCount: 8,
  timestamps: [0, 1, 4, 29, 31, 33, 40, 81],
};

test("Bilibili uses irregular timestamps, immediately loads the hovered sheet and crops a partial last row", async (t) => {
  const f = fixture(t, bilibili);
  assert.deepEqual(f.requests, ["detail:0"]);
  await f.resolve(0, 480, 180);
  const position = () => [f.tile.value?.x, f.tile.value?.y];
  await f.hover(0);
  assert.deepEqual(position(), [0, 0]);
  await f.hover(0.28999);
  assert.deepEqual(position(), [320, 0]);
  await f.hover(0.29);
  assert.deepEqual(position(), [0, 90]);
  await f.hover(0.399);
  assert.deepEqual(position(), [320, 90]);
  await f.hover(0.4);
  assert.deepEqual(f.requests, ["detail:0", "detail:1"]);
  assert.equal(f.tile.value, null);
  await f.resolve(1, 320, 90);
  assert.deepEqual(position(), [0, 0]);
  await f.hover(1, 500);
  assert.deepEqual(position(), [160, 0]);
  await f.hover(null);
  await f.hover(0.01);
  assert.deepEqual(position(), [160, 0]);
  assert.deepEqual(f.requests, ["detail:0", "detail:1"]);
});

test("Bilibili retries a failed preload on the next movement within the same tile after cooldown", async (t) => {
  const f = fixture(t, { ...bilibili, rows: 3 });
  f.reads[0].reject(new Error("preload failed"));
  await settle();
  await f.hover(0.1);
  t.mock.timers.tick(14_999);
  await f.hover(0.11);
  assert.deepEqual(f.requests, ["detail:0"]);
  t.mock.timers.tick(1);
  await settle();
  assert.equal(f.requests.length, 1);
  await f.hover(0.12);
  await f.hover(0.13);
  assert.deepEqual(f.requests, ["detail:0", "detail:0"]);

  f.reads[1].reject(new Error("retry failed"));
  await settle();
  t.mock.timers.tick(14_999);
  await f.hover(0.14);
  assert.equal(f.requests.length, 2);
  t.mock.timers.tick(1);
  await f.hover(0.15);
  assert.equal(f.requests.length, 3);
  await f.resolve(2, 480, 270);
  await f.hover(0.16);
  assert.equal(f.tile.value?.x, 320);
  assert.equal(f.requests.length, 3);
});

test("Bilibili does not queue a cooling sheet behind another download", async (t) => {
  const f = fixture(t, bilibili);
  f.reads[0].reject(new Error("preload failed"));
  await settle();
  await f.hover(0.9);
  assert.deepEqual(f.requests, ["detail:0", "detail:1"]);
  t.mock.timers.tick(14_999);
  await f.hover(0.1);
  t.mock.timers.tick(1);
  await f.resolve(1, 320, 90);
  assert.equal(f.tile.value, null);
  assert.equal(f.requests.length, 2);
  await f.hover(0.11);
  assert.deepEqual(f.requests, ["detail:0", "detail:1", "detail:0"]);
});

test("a late Bilibili layout targets the current hover and follows changes to playback duration", async (t) => {
  const f = fixture(t, bilibili, 0.5);
  assert.deepEqual(f.requests, ["detail:1"]);
  await f.resolve(0, 480, 90);
  assert.equal(f.tile.value?.x, 0);
  f.duration.value = 180;
  await vue.nextTick();
  assert.equal(f.tile.value?.x, 160);
  f.duration.value = 0;
  await vue.nextTick();
  assert.equal(f.tile.value, null);
  f.duration.value = 50;
  await vue.nextTick();
  assert.deepEqual(f.requests, ["detail:1", "detail:0"]);
  await f.resolve(1, 480, 180);
  assert.equal(f.tile.value?.x, 320);
});

test("Bilibili coalesces rapid moves during warmup and ignores a late response after leaving", async (t) => {
  const f = fixture(t, { ...bilibili, columns: 2, rows: 1 });
  await f.hover(0);
  await f.hover(0.15);
  await f.hover(0.31);
  await f.hover(0.9);
  assert.deepEqual(f.requests, ["detail:0"]);
  await f.resolve(0, 320, 90);
  assert.deepEqual(f.requests, ["detail:0", "detail:3"]);
  assert.equal(f.tile.value, null);
  await f.hover(0.15);
  await f.hover(null);
  await f.resolve(1, 320, 90);
  assert.equal(f.tile.value, null);
  await f.hover(0.9);
  assert.equal(f.tile.value?.x, 160);
  assert.equal(f.requests.length, 2);
});

test("Bilibili keeps the last thumbnail at a shared timestamp and evicts old sheets within the cache budget", async (t) => {
  const timestamps = Array.from({ length: 600 }, (_, i) => Math.floor(i / 2));
  const f = fixture(t, { rows: 10, columns: 10, frameCount: timestamps.length, timestamps });
  f.duration.value = 300;
  for (let i = 0; i < 6; i++) {
    await f.hover(i / 6);
    assert.equal(f.requests[i], `detail:${i}`);
    await f.resolve(i, 1600, 900);
    assert.equal(f.tile.value?.x, 160);
  }
  // Only five 1600 x 900 decoded sheets fit in 32 MiB.
  await f.hover(1 / 6);
  assert.equal(f.requests.length, 6);
  await f.hover(0);
  assert.equal(f.requests[6], "detail:0");
});

test("preloaded medium and detail show the same frame across different grids and a cropped last sheet", async (t) => {
  const f = fixture(t, { width: 159, frameCount: 203, medium, overview });
  assert.deepEqual(f.requests, ["medium:0", "medium:1"]);
  await f.resolve(1, 800, 450);
  await f.resolve(0, 800, 450);
  await f.resolve(2, 240, 45);
  const tile = () => [f.tile.value?.x, f.tile.value?.y, f.tile.value?.width, f.tile.value?.height];
  await f.move(114, 499);
  assert.deepEqual(tile(), [320, 45, 80, 45]);
  await f.move(114.1, 499);
  assert.deepEqual(f.requests, ["medium:0", "medium:1", "medium:2"]);
  await f.move(114.1, 1);
  assert.equal(f.requests[3], "detail:4");
  await f.resolve(3, 800, 450);
  assert.deepEqual(tile(), [640, 180, 160, 90]);
  await f.move(203);
  assert.deepEqual(tile(), [160, 0, 80, 45]);
  assert.equal(f.requests[4], "detail:8");
  await f.resolve(4, 480, 90);
  assert.deepEqual(tile(), [320, 0, 160, 90]);
  await f.move(null);
  await f.move(114, 0);
  assert.deepEqual(tile(), [640, 180, 160, 90]);
  assert.equal(f.requests.length, 5);
});

test("five medium sheets preload with bounded concurrency, prioritizing hover and stopping on dispose", async (t) => {
  const f = fixture(t, { frameCount: 500, medium: { ...medium, frameCount: 500 }, overview });
  await f.move(490, 0);
  assert.deepEqual(f.requests, ["medium:0", "medium:1"]);
  await f.resolve(1, 800, 450);
  assert.deepEqual(f.requests, ["medium:0", "medium:1", "medium:4"]);
  await f.resolve(2, 800, 450);
  assert.equal(f.tile.value?.width, 80);
  assert.equal(f.requests[3], "medium:2");
  f.scope.stop();
  await f.resolve(0, 800, 450);
  await f.resolve(3, 800, 450);
  assert.equal(f.requests.length, 4);
  assert.equal(f.tile.value, null);
});

test("long timelines warm only the overview and skip obsolete medium requests", async (t) => {
  const f = fixture(t, { frameCount: 600, medium: { ...medium, frameCount: 600 }, overview });
  assert.deepEqual(f.requests, ["overview:0"]);
  await f.resolve(0, 480, 270);
  await f.move(50, 50);
  await f.move(200, 50);
  await f.move(550, 50);
  assert.equal(f.tile.value?.width, 48);
  assert.deepEqual(f.requests, ["overview:0", "medium:0"]);
  await f.resolve(1, 800, 450);
  assert.equal(f.tile.value?.width, 48);
  assert.equal(f.requests[2], "medium:5");
  await f.resolve(2, 800, 450);
  assert.equal(f.tile.value?.width, 80);
  await f.move(50, 0);
  assert.equal(f.tile.value?.width, 80);
  await f.move(201, 10);
  await f.move(401, 10);
  await f.move(null);
  await f.resolve(3, 800, 450);
  assert.deepEqual(f.requests, ["overview:0", "medium:0", "medium:5", "medium:2"]);
});

test("a failed medium preload fetches one fallback and late sheets never replace detail", async (t) => {
  const f = fixture(t, { frameCount: 203, medium, overview });
  f.reads[0].reject(new Error("unavailable"));
  await settle();
  assert.deepEqual(f.requests, ["medium:0", "medium:1", "overview:0", "medium:2"]);
  await f.resolve(2, 480, 270);
  await f.move(1, 100);
  assert.equal(f.tile.value?.width, 48);
  await f.move(101);
  assert.equal(f.requests[4], "detail:4");
  await f.resolve(4, 800, 450);
  await f.resolve(1, 800, 450);
  assert.equal(f.tile.value?.width, 160);
  await f.move(150, 0);
  assert.equal(f.tile.value?.width, 80);
  await f.move(1, 0);
  assert.equal(f.tile.value?.width, 48);
  assert.equal(f.requests.length, 5);
});

test("warm overview covers first hover immediately then upgrades to the actual cell size", async (t) => {
  const f = fixture(t, { width: 159, frameCount: 203, overview });
  assert.deepEqual(f.requests, ["overview:0"]);
  await f.resolve(0, 480, 270);
  assert.equal(f.tile.value, null);
  const tile = () => [f.tile.value?.x, f.tile.value?.y, f.tile.value?.width, f.tile.value?.height];
  await f.move(114, 499);
  assert.deepEqual(f.requests, ["overview:0"]);
  assert.deepEqual(tile(), [288, 135, 48, 27]);
  await f.move(114, 1);
  assert.deepEqual(f.requests, ["overview:0", "detail:4"]);
  await f.resolve(1, 800, 450);
  assert.deepEqual(tile(), [640, 180, 160, 90]);
  await f.move(203);
  assert.deepEqual(tile(), [432, 243, 48, 27]);
  await f.resolve(2, 480, 90);
  assert.deepEqual(tile(), [320, 0, 160, 90]);
  await f.move(113, 0);
  assert.deepEqual(tile(), [480, 180, 160, 90]);
  assert.deepEqual(f.requests, ["overview:0", "detail:4", "detail:8"]);
});

test("every movement restarts the 500 ms wait, including within a single tile", async (t) => {
  const f = fixture(t, { overview });
  await f.resolve(0, 480, 270);
  for (const frame of [0, 2, 32, 32.1, 32.2]) {
    await f.move(frame, 499);
    assert.equal(f.tile.value?.width, 48);
    assert.deepEqual(f.requests, ["overview:0"]);
  }
  await f.move(32.2, 1);
  assert.deepEqual(f.requests, ["overview:0", "detail:1"]);
  await f.resolve(1, 800, 450);
  await f.move(33, 0);
  assert.equal(f.tile.value?.width, 160);
  await f.move(4, 499);
  assert.equal(f.tile.value?.width, 48);
  await f.move(34, 0);
  assert.equal(f.tile.value?.width, 160);
  await f.move(34, 500);
  assert.deepEqual(f.requests, ["overview:0", "detail:1"]);
});

test("leaving the bar or disposing the preview cancels an unexpired timer", async (t) => {
  const f = fixture(t, { overview });
  await f.resolve(0, 480, 270);
  await f.move(1, 499);
  await f.move(null);
  assert.equal(f.tile.value, null);
  await f.move(1, 499);
  f.scope.stop();
  t.mock.timers.tick(500);
  await settle();
  assert.deepEqual(f.requests, ["overview:0"]);
});

test("late overview never replaces detail and remains available after a bad sheet", async (t) => {
  const f = fixture(t, { overview });
  await f.move(0);
  assert.deepEqual(f.requests, ["overview:0", "detail:0"]);
  await f.resolve(1, 800, 450);
  await f.resolve(0, 480, 270);
  assert.equal(f.tile.value?.width, 160);
  await f.move(31);
  await f.resolve(2, 160, 90);
  assert.equal(f.tile.value?.width, 48);
});

test("short clips also wait for a pause before loading their single detail sheet", async (t) => {
  const f = fixture(t, { frameCount: 20, overview });
  await f.resolve(0, 480, 270);
  await f.move(19, 499);
  assert.deepEqual(f.requests, ["overview:0"]);
  await f.move(19, 1);
  await f.resolve(1, 800, 360);
  assert.equal(f.tile.value?.y, 270);
  await f.move(0, 0);
  assert.equal(f.tile.value?.width, 160);
  assert.deepEqual(f.requests, ["overview:0", "detail:0"]);
});

test("without an overview, hover waits for detail, reuses sheets and clamps the last frame", async (t) => {
  const f = fixture(t);
  await f.move(1, 499);
  assert.equal(f.tile.value, null);
  assert.deepEqual(f.requests, []);
  await f.move(1, 1);
  assert.deepEqual(f.requests, ["detail:0"]);
  await f.move(8);
  assert.deepEqual(f.requests, ["detail:0"]);
  f.reads[0].resolve(new ArrayBuffer(1));
  await settle();
  const position = () => [f.tile.value?.x, f.tile.value?.y];
  assert.deepEqual(position(), [480, 90]);
  await f.move(null);
  assert.equal(f.tile.value, null);
  await f.move(0, 0);
  assert.deepEqual(position(), [0, 0]);
  await f.move(103);
  assert.deepEqual(f.requests, ["detail:0", "detail:4"]);
  f.reads[1].resolve(new ArrayBuffer(1));
  await settle();
  assert.deepEqual(position(), [320, 0]);
});

test("rapid seeks drop intermediate requests and never show late images", async (t) => {
  const f = fixture(t);
  await f.move(0);
  await f.move(27);
  await f.move(51);
  assert.deepEqual(f.requests, ["detail:0"]);
  f.reads[0].resolve(new ArrayBuffer(1));
  await settle();
  assert.equal(f.tile.value, null);
  assert.deepEqual(f.requests, ["detail:0", "detail:2"]);
  f.scope.stop();
  f.reads[1].resolve(new ArrayBuffer(1));
  await settle();
  assert.equal(f.tile.value, null);
});

test("a failed sheet stays hidden and does not cause a retry on every hover", async (t) => {
  const f = fixture(t);
  await f.move(25);
  f.reads[0].reject(new Error("preview unavailable"));
  await settle();
  await f.move(null);
  await f.move(30);
  assert.equal(f.tile.value, null);
  assert.deepEqual(f.requests, ["detail:1"]);
});
