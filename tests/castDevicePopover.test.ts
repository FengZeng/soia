import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { setImmediate as settle } from "node:timers/promises";
import ts from "typescript";
import * as vue from "vue";
import { compileScript, parse } from "vue/compiler-sfc";
import type { CastDeviceDto } from "../src/core-client/generated/CastDeviceDto.ts";
import type { CastSnapshotDto } from "../src/core-client/generated/CastSnapshotDto.ts";

const source = (path: string) => readFileSync(new URL(`../src/${path}`, import.meta.url), "utf8");
const load = (code: string, dependencies: Record<string, unknown>) => {
  const { outputText } = ts.transpileModule(code, {
    compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.CommonJS },
  });
  const exports = {};
  new Function("require", "exports", "window", outputText)(
    (id: string) => dependencies[id], exports, { addEventListener() {}, removeEventListener() {} },
  );
  return exports;
};

// Render the actual template without a browser or CSS transitions.
type Element = {
  tag: string; text: string; props: Record<string, unknown>; children: Element[]; parent?: Element;
};
const element = (tag: string, text = ""): Element => ({ tag, text, props: {}, children: [] });
const renderer = vue.createRenderer<Element, Element>({
  createElement: (tag) => element(tag),
  createText: (text) => element("#text", text),
  createComment: () => element("#comment"),
  patchProp: (node, key, _, value) => { node.props[key] = value; },
  setElementText: (node, text) => { node.text = text; },
  setText: (node, text) => { node.text = text; },
  insert: (node, parent, anchor) => {
    node.parent = parent;
    parent.children.splice(anchor ? parent.children.indexOf(anchor) : parent.children.length, 0, node);
  },
  remove: (node) => { if (node.parent) node.parent.children.splice(node.parent.children.indexOf(node), 1); },
  parentNode: (node) => node.parent ?? null,
  nextSibling: (node) => node.parent?.children[node.parent.children.indexOf(node) + 1] ?? null,
});
const descendants = (node: Element): Element[] => [node, ...node.children.flatMap(descendants)];

const mountPopover = (client: object) => {
  const filename = "CastDevicePopover.vue";
  const { descriptor } = parse(source(`components/${filename}`), { filename });
  const script = compileScript(descriptor, { id: "popover", inlineTemplate: true });
  const component = load(script.content, {
    vue: { ...vue, Transition: vue.BaseTransition },
    "../composables/useCasting": load(source("composables/useCasting.ts"), { vue }),
    "../core-client/tauriCastingClient": { tauriCastingClient: client },
  }) as { default: vue.Component };
  const root = element("root");
  const app = renderer.createApp(component.default, { isFileLoaded: true });
  const button = (label: string) => {
    const match = descendants(root).find((node) => node.tag === "button" &&
      (node.props["aria-label"] === label || descendants(node).some((child) => child.text === label)));
    assert.ok(match, `Missing button: ${label}`);
    return match.props;
  };
  const click = (label: string) => (button(label).onClick as (event: Event) => void)(new Event("click"));
  app.mount(root);
  return { app, root, click, button };
};

test("opening the cast menu preserves a control failure and Retry supersedes the background scan", async () => {
  const scans: boolean[] = [];
  const backgroundScan = Promise.withResolvers<CastDeviceDto[]>();
  const failure: CastSnapshotDto = {
    revision: 10, device: null, sessionId: null, phase: "error", mediaTitle: null,
    position: 0, duration: 0, volume: 100, muted: false, seekable: false,
    lastError: { code: "commandFailed", deviceId: "tv", message: "Pause failed" },
  };
  let emitSnapshot!: (snapshot: CastSnapshotDto) => void;
  const { app, root, click } = mountPopover({
    subscribe: (listener: typeof emitSnapshot) => { emitSnapshot = listener; return () => {}; },
    getSnapshot: async () => failure,
    getDevices: async () => [],
    discover: async (background: boolean) => {
      scans.push(background);
      if (scans.length === 1) return [];
      if (background) return backgroundScan.promise;
      emitSnapshot({ ...failure, revision: 12, phase: "idle", lastError: null });
      return [];
    },
  });
  const messages = () => descendants(root).map((node) => node.text).join(" ");
  try {
    await settle();
    click("Cast");
    await settle();
    assert.deepEqual(scans, [true, true]);
    assert.match(messages(), /Pause failed/);
    click("Retry");
    await settle();
    assert.deepEqual(scans, [true, true, false]);
    backgroundScan.reject(new Error("Stale scan failed"));
    await settle();
    assert.doesNotMatch(messages(), /Pause failed|Stale scan failed/);
  } finally { app.unmount(); }
});

test("current receiver cannot reconnect, switching is single-flight and stopping enables it again", async () => {
  const receivers: CastDeviceDto[] = ["Lounge", "Kitchen"].map((name) => ({
    id: name.toLowerCase(), protocol: "dlna", name, modelName: null, address: "", lastSeenAt: 0,
    capabilities: { play: true, pause: true, seek: true, stop: true, volume: true },
  }));
  let revision = 0;
  const snapshot = (device: CastDeviceDto | null): CastSnapshotDto => ({
    revision: ++revision, device, sessionId: device?.id ?? null, phase: device ? "playing" : "idle",
    mediaTitle: null, position: 42, duration: 90, volume: 60, muted: false, seekable: true, lastError: null,
  });
  const calls: string[] = [];
  const gate = Promise.withResolvers<void>();
  const client = {
    subscribe: () => () => {},
    getSnapshot: async () => snapshot(receivers[0]),
    getDevices: async () => receivers,
    discover: async () => structuredClone(receivers),
    connect: async (id: string) => {
      calls.push(id);
      await gate.promise;
      return snapshot(receivers.find((device) => device.id === id)!);
    },
    disconnect: async () => snapshot(null),
  };
  const { app, click, button } = mountPopover(client);
  try {
    click("Cast");
    await settle();
    assert.equal(button("Lounge").disabled, true);
    assert.equal(button("Lounge")["aria-current"], "true");
    assert.equal(button("Current device"), button("Lounge"));
    click("Lounge"); // Direct invocation also exercises the shared composable's guard.
    assert.deepEqual(calls, []);
    assert.equal(button("Kitchen").disabled, false);
    click("Kitchen");
    click("Kitchen"); // A second event can arrive before Vue patches the disabled state.
    await vue.nextTick();
    assert.equal(button("Kitchen").disabled, true);
    assert.deepEqual(calls, ["kitchen"]);
    gate.resolve();
    await settle();
    assert.equal(button("Kitchen").disabled, true);
    assert.equal(button("Current device"), button("Kitchen"));
    assert.equal(button("Lounge").disabled, false);
    click("Stop Casting");
    await settle();
    assert.equal(button("Kitchen").disabled, false);
    assert.equal(button("Kitchen")["aria-current"], undefined);
    click("Kitchen");
    await settle();
    assert.deepEqual(calls, ["kitchen", "kitchen"]);
  } finally { app.unmount(); }
});
