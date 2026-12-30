import assert from "node:assert/strict";
import test from "node:test";
import * as vue from "vue";
import { compileScript, parse } from "vue/compiler-sfc";
import { createRenderer, descendants, element, load, source } from "./vueRenderer.ts";

test("seek bar previews the hovered time by default and respects an explicit opt-out", async (t) => {
  const filename = "SeekBar.vue";
  const { descriptor } = parse(source("components/player-controls/" + filename), { filename });
  const script = compileScript(descriptor, { id: "seek-bar", inlineTemplate: true });
  const seekBar = (load(script.content, { vue }) as { default: vue.Component }).default;
  const options = vue.reactive<{ showHoverTooltip?: boolean; disabled?: boolean }>({});
  const root = element("root");
  let preview: number | null = null;
  const app = createRenderer(element("body")).createApp(() => vue.h(seekBar, {
    ...options, duration: 120, progressPercent: 10, bufferedPercent: 20, formatTime: String,
  }, {
    preview: ({ ratio }: { ratio: number | null }) => { preview = ratio; },
  }));
  app.mount(root);
  t.after(() => app.unmount());
  const area = root.children[0];
  Object.assign(area, { getBoundingClientRect: () => ({ left: 50, width: 200 }) });
  const tooltip = () => descendants(area).find(node => node.props.class === "time-tooltip");
  const hover = async (clientX: number) => {
    (area.props.onMousemove as (event: { clientX: number }) => void)({ clientX });
    await vue.nextTick();
  };

  await hover(100);
  assert.equal(tooltip()?.text, "30");
  assert.equal(preview, 0.25);
  await hover(200);
  assert.equal(tooltip()?.text, "90");
  assert.equal(preview, 0.75);
  (area.props.onMouseleave as () => void)();
  await vue.nextTick();
  assert.equal(tooltip(), undefined);
  assert.equal(preview, null);

  options.disabled = true;
  await hover(100);
  assert.equal(tooltip(), undefined);
  assert.equal(preview, null);
  options.disabled = false;
  options.showHoverTooltip = false;
  await hover(100);
  assert.equal(tooltip(), undefined);
  assert.equal(preview, null);

  options.showHoverTooltip = true;
  Object.assign(area, { setPointerCapture() {} });
  await vue.nextTick();
  (area.props.onPointerdown as (event: unknown) => void)({
    button: 0, pointerId: 1, clientX: 260, preventDefault() {},
  });
  await vue.nextTick();
  assert.equal(preview, 1);
  assert.equal(tooltip()?.text, "120");
});
