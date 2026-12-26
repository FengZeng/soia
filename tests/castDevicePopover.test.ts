import assert from "node:assert/strict";
import test from "node:test";
import { setImmediate as settle } from "node:timers/promises";
import { createRenderer, descendants, element, load, source } from "./vueRenderer.ts";
import * as vue from "vue";
import { compileScript, parse } from "vue/compiler-sfc";
import type { CastDeviceDto } from "../src/core-client/generated/CastDeviceDto.ts";
import type { CastSnapshotDto } from "../src/core-client/generated/CastSnapshotDto.ts";

const mountPopover = (client: object, recovery?: { error: vue.Ref<string>; pending: vue.Ref<boolean>; retry: () => void }, receiving = vue.ref(false)) => {
  const settings = load(source("mock/settings.ts"), { "../constants/theme": load(source("constants/theme.ts"), {}) });
  const i18n = load(source("i18n/index.ts"), {
    vue, "../mock/settings": settings,
    "./locales/en": load(source("i18n/locales/en.ts"), {}),
    "./locales/zh-CN": load(source("i18n/locales/zh-CN.ts"), { "../../mock/settings": settings }),
  }) as { setSettingsLocale(locale: "en" | "zh-CN"): void };
  const component = (filename: string) => {
    const { descriptor } = parse(source(`components/${filename}`), { filename });
    const script = compileScript(descriptor, { id: "popover", inlineTemplate: true });
    return (load(script.content, {
      vue: { ...vue, Transition: vue.BaseTransition },
      "../i18n": i18n,
      "../composables/useCasting": load(source("composables/useCasting.ts"), { vue }),
      "../core-client/tauriCastingClient": { tauriCastingClient: client },
    }) as { default: vue.Component }).default;
  };
  const root = element("root");
  const body = element("body");
  const popover = component("CastDevicePopover.vue");
  const overlays = recovery && component("PlaybackOverlays.vue");
  const app = createRenderer(body).createApp(() => [
    vue.h(popover, { receiving: receiving.value, isFileLoaded: !recovery?.error.value, castMirrorPending: recovery?.pending.value }),
    overlays && vue.h(overlays, {
      isLoading: false, loadError: recovery!.error.value, showStatusOverlay: false, statusOverlayMode: "pause",
      onRetryLoad: recovery!.retry,
    }),
  ]);
  const button = (label: string) => {
    const match = descendants(root).find((node) => node.tag === "button" &&
      (node.props["aria-label"] === label || descendants(node).some((child) => child.text === label)));
    assert.ok(match, `Missing button: ${label}`);
    return match.props;
  };
  const click = (label: string) => (button(label).onClick as (event: Event) => void)(new Event("click"));
  app.mount(root);
  return { app, root, body, click, button, setLocale: i18n.setSettingsLocale };
};

test("only an interrupted stream shows a temporary localized notice outside the hidden player header", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const playing: CastSnapshotDto = {
    revision: 1, phase: "playing", sessionId: "cast", device: null, mediaTitle: null,
    position: 123, duration: 600, volume: 40, muted: false, seekable: false, lastError: null,
  };
  const interrupted: CastSnapshotDto = {
    ...playing, revision: 2, sessionId: null, phase: "disconnected",
    lastError: { code: "mediaUnavailable", message: "Raw producer error with private URL", deviceId: "tv" },
  };
  const device: CastDeviceDto = {
    id: "tv", protocol: "dlna", name: "TV", modelName: null, address: "", lastSeenAt: 0,
    capabilities: { play: true, pause: true, seek: true, stop: true, volume: true },
  };
  let emitSnapshot!: (snapshot: CastSnapshotDto) => void;
  const { app, body, root, click, setLocale } = mountPopover({
    subscribe: (listener: typeof emitSnapshot) => { emitSnapshot = listener; return () => {}; },
    getSnapshot: async () => playing,
    getDevices: async () => [device],
    discover: async () => [device],
    connect: async () => { throw new Error("Failed to resolve new media"); },
  });
  const notice = () => descendants(body).find((node) => node.props.role === "status")?.text;
  try {
    await settle();
    emitSnapshot(interrupted);
    await vue.nextTick();
    assert.equal(notice(), "Casting stopped because the media stream was interrupted. Select the device to cast again.");
    t.mock.timers.tick(4000);
    setLocale("zh-CN");
    emitSnapshot({ ...interrupted, revision: 3 });
    await vue.nextTick();
    const translated = "媒体流中断，投屏已停止。请重新选择设备继续投屏。";
    assert.equal(notice(), translated);
    t.mock.timers.tick(2000);
    await vue.nextTick();
    assert.equal(notice(), undefined);
    click("Cast");
    await settle();
    const menu = descendants(root).map((node) => node.text).join(" ");
    assert.ok(menu.includes(translated));
    assert.doesNotMatch(menu, /private URL|Retry/);
    click("Cast");
    emitSnapshot({ ...playing, revision: 4 });
    await vue.nextTick();
    emitSnapshot({ ...interrupted, revision: 5 });
    await vue.nextTick();
    assert.equal(notice(), translated);
    emitSnapshot({ ...playing, revision: 6 });
    await vue.nextTick();
    assert.equal(notice(), undefined);
    emitSnapshot({ ...interrupted, revision: 7, lastError: { code: "deviceDisconnected", message: "Offline", deviceId: "tv" } });
    await vue.nextTick();
    assert.equal(notice(), undefined);
    emitSnapshot({ ...interrupted, revision: 8, phase: "error" });
    await vue.nextTick();
    assert.equal(notice(), undefined);
    click("Cast");
    emitSnapshot({ ...interrupted, revision: 9 });
    await settle();
    assert.equal(notice(), undefined);
    assert.ok(descendants(root).some((node) => node.text.includes(translated)));
    click("TV");
    await settle();
    assert.ok(descendants(root).some((node) => node.text.includes("Failed to resolve new media")));
  } finally { app.unmount(); }
});

const interruptedClient = () => ({
    subscribe: () => () => {},
    getSnapshot: async () => ({
      revision: 5, phase: "disconnected", sessionId: null,
      lastError: { code: "mediaUnavailable", message: "Raw error details", deviceId: "tv" },
    }),
    getDevices: async () => [],
    discover: async () => [],
});

test("playback and casting localize the macOS browser permission instructions", async () => {
  const message = "macOS blocked access to browser cookies. In System Settings > Privacy & Security > Files & Folders, expand Soia and turn on the switch for your browser.";
  const { app, root, click, setLocale } = mountPopover({
    ...interruptedClient(),
    getSnapshot: async () => ({ revision: 1, phase: "error", lastError: { code: "commandFailed", message } }),
  }, { pending: vue.ref(false), error: vue.ref(message), retry: () => {} });
  const messages = () => descendants(root).map((node) => node.text).join(" ");
  try {
    click("Cast");
    await settle();
    assert.equal(messages().split(message).length - 1, 2);
    setLocale("zh-CN");
    await vue.nextTick();
    assert.equal(messages().split("系统设置 > 隐私与安全 > 文件和文件夹").length - 1, 2);
    assert.match(messages(), /展开 Soia，打开对应浏览器的开关/);
    assert.doesNotMatch(messages(), /终端|macOS blocked|Unable to open media/);
  } finally { app.unmount(); }
});

test("the playback card explains a YouTube JavaScript failure in Chinese", async () => {
  const error = vue.ref("YouTube's JavaScript challenge failed. Check that yt-dlp can run Deno and that yt-dlp and yt-dlp-ejs are up to date.");
  const { app, root, setLocale } = mountPopover(interruptedClient(), {
    pending: vue.ref(false), error, retry: () => {},
  });
  try {
    setLocale("zh-CN");
    await settle();
    const text = descendants(root).map((node) => node.text).join(" ");
    assert.match(text, /YouTube 的 JavaScript 验证失败.*Deno.*yt-dlp-ejs/);
    assert.doesNotMatch(text, /分辨率|编码|challenge failed/);
  } finally { app.unmount(); }
});

test("an interruption waits for confirmed local playback before offering recast", async () => {
  const pending = vue.ref(true);
  const calls: string[] = [];
  const devices = [{ id: "tv", name: "TV", protocol: "dlna", capabilities: { play: true, pause: true, seek: true } }];
  const { app, body, button, click } = mountPopover({
    ...interruptedClient(),
    getDevices: async () => devices,
    discover: async () => devices,
    connect: async (id: string) => {
      calls.push(id);
      return { revision: 6, phase: "playing", sessionId: "cast", device: devices[0], lastError: null };
    },
  }, {
    pending, error: vue.ref(""), retry: () => {},
  });
  try {
    await settle();
    assert.ok(!descendants(body).some((node) => node.props.role === "status"));
    click("Cast");
    await settle();
    assert.equal(button("TV").disabled, true);
    click("Cast");
    pending.value = false;
    await vue.nextTick();
    assert.ok(descendants(body).some((node) => node.text.includes("Select the device to cast again")));
    click("Cast");
    await settle();
    assert.equal(button("TV").disabled, false);
    click("TV");
    await settle();
    assert.deepEqual(calls, ["tv"]);
  } finally { app.unmount(); }
});

test("a local recovery card suppresses duplicate notices in both interruption orders", async () => {
  const message = "The cast stream was interrupted and local playback is unavailable. Retry to play on this device.";
  for (const castFirst of [false, true]) {
    let attempts = 0;
    const pending = vue.ref(castFirst);
    const error = vue.ref(castFirst ? "" : message);
    const { app, body, root, click, setLocale } = mountPopover(interruptedClient(), {
      pending, error, retry: () => { attempts += 1; },
    });
    const notices = () => descendants(body).filter((node) => node.props.role === "status");
    try {
      await settle();
      assert.equal(notices().length, 0, "the previous file's loaded flag cannot trigger a recast hint");
      pending.value = false;
      error.value = message;
      await vue.nextTick();
      assert.equal(notices().length, 0);
      assert.equal(descendants(root).filter((node) => node.props.role === "alert").length, 1);
      setLocale("zh-CN");
      click("Cast");
      await settle();
      const menu = descendants(root).map((node) => node.text).join(" ");
      assert.match(menu, /投屏媒体流中断，本机也未能打开视频/);
      assert.doesNotMatch(menu, /Raw error|Select the device|重新选择设备|Retry|Unable to open media/);
      click("重试");
      assert.equal(attempts, 1);
      error.value = "";
      await vue.nextTick();
      assert.equal(notices().length, 0, "a new successful load cannot replay the old interruption");
    } finally { app.unmount(); }
  }
});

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

test("incoming casts allow discovery but block sending until the receiver is stopped", async () => {
  const receiving = vue.ref(true);
  const calls: string[] = [];
  const snapshot = {
    revision: 1, device: null, sessionId: null, phase: "idle", mediaTitle: null,
    position: 0, duration: 0, volume: 100, muted: false, seekable: false, lastError: null,
  };
  const { app, root, click, button } = mountPopover({
    subscribe: () => () => {},
    getSnapshot: async () => snapshot,
    getDevices: async () => [],
    discover: async () => [{ id: "tv", name: "TV", protocol: "dlna", capabilities: { play: true } }],
    connect: async (id: string) => { calls.push(id); return snapshot; },
  }, undefined, receiving);
  try {
    click("Cast");
    await settle();
    assert.ok(descendants(root).some((node) => node.text.includes("Stop receiving")));
    assert.equal(button("TV").disabled, true);
    click("TV");
    assert.deepEqual(calls, []);
    receiving.value = false;
    await vue.nextTick();
    assert.equal(button("TV").disabled, false);
    click("TV");
    await settle();
    assert.deepEqual(calls, ["tv"]);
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
