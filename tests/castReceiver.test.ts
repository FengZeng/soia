import assert from "node:assert/strict";
import test from "node:test";
import { setImmediate as settle } from "node:timers/promises";
import * as vue from "vue";
import { compileScript, parse } from "vue/compiler-sfc";
import { createRenderer, descendants, element, load, source } from "./vueRenderer.ts";

test("receiver controls allow next for timed media and keep local navigation unchanged", async () => {
  const filename = "LeftControls.vue";
  const { descriptor } = parse(source("components/player-controls/" + filename), { filename });
  const script = compileScript(descriptor, { id: "receiver-controls", inlineTemplate: true });
  const controls = (load(script.content, { vue }) as { default: vue.Component }).default;
  const media = vue.reactive({ receiving: true, receiverCanNext: true, duration: 120, isLivePlayback: false });
  const root = element("root");
  let next = 0;
  const app = createRenderer(element("body")).createApp(() => vue.h(controls, {
    ...media, isPlaying: true, currentTime: 10, volume: 50, badges: [],
    passthroughActive: false, formatTime: String, onNextTrack: () => { next++; },
  }));
  app.mount(root);
  const buttons = () => descendants(root).filter(node => node.tag === "button").map(node => node.props);
  assert.equal(buttons()[0].disabled, true);
  assert.equal(buttons()[2].disabled, false);
  (buttons()[2].onClick as () => void)();
  assert.equal(next, 1);
  media.receiverCanNext = false;
  await vue.nextTick();
  assert.equal(buttons()[2].disabled, true);
  media.isLivePlayback = true;
  await vue.nextTick();
  assert.equal(buttons()[2].disabled, true);
  assert.match(String(buttons()[2].title), /live streams/);
  media.isLivePlayback = false;
  media.duration = 0;
  await vue.nextTick();
  assert.equal(buttons()[2].disabled, true);
  media.receiving = false;
  await vue.nextTick();
  assert.equal(buttons()[0].disabled, false);
  assert.equal(buttons()[2].disabled, false);
  app.unmount();
});

test("web remote follows receiver capability even with a positive live duration", async () => {
  const filename = "RemotePlaybackPanel.vue";
  const { descriptor } = parse(source("remote/" + filename), { filename });
  const script = compileScript(descriptor, { id: "remote-playback", inlineTemplate: true });
  const coreClientKey = Symbol();
  const panel = (load(script.content, {
    vue: { ...vue, vModelText: {}, vModelSelect: {} },
    "../components/player-controls/SeekBar.vue": { default: () => null },
    "../core-client/coreClientKey": { coreClientKey },
    "../features/playback/playbackController": load(source("features/playback/playbackController.ts"), {}),
    "../features/playback/playbackDerivedState": load(source("features/playback/playbackDerivedState.ts"), {}),
    "../utils/playbackDisplay": load(source("utils/playbackDisplay.ts"), {}),
    "../utils/trackDisplay": {},
    "./remoteCoreClient": { remoteConnectionState: vue.ref("connected") },
    "./useRemotePlaybackErrors": load(source("remote/useRemotePlaybackErrors.ts"), { vue }),
  }) as { default: vue.Component }).default;
  const initial = {
    playbackKey: "soia-receiver://first", receiverCanNext: false, duration: 120, revision: 1,
    sourceLoading: false, tracks: [], position: 1, speed: 1, volume: 50, isPlaying: true,
  };
  let publish!: (state: typeof initial) => void;
  const root = element("root");
  const app = createRenderer(element("body")).createApp(panel);
  app.provide(coreClientKey, {
    getSnapshot: async () => initial,
    subscribe(listener: typeof publish) { publish = listener; return () => {}; },
  });
  app.mount(root);
  await settle();
  const disabled = (label: string) =>
    descendants(root).find(node => node.props["aria-label"] === label)?.props.disabled;
  assert.equal(disabled("Next item"), true);
  assert.equal(disabled("Previous item"), true);
  publish({ ...initial, revision: 2, receiverCanNext: true });
  await vue.nextTick();
  assert.equal(disabled("Next item"), false);
  assert.equal(disabled("Previous item"), true);
  publish({ ...initial, revision: 3, playbackKey: "local.mp4" });
  await vue.nextTick();
  assert.equal(disabled("Next item"), false);
  assert.equal(disabled("Previous item"), false);
  app.unmount();
});

const settings = load(source("mock/settings.ts"), { "../constants/theme": load(source("constants/theme.ts"), {}) });
const i18n = load(source("i18n/index.ts"), {
  vue, "../mock/settings": settings,
  "./locales/en": load(source("i18n/locales/en.ts"), {}),
  "./locales/zh-CN": load(source("i18n/locales/zh-CN.ts"), { "../../mock/settings": settings }),
});
const filename = "SettingsPanel.vue";
const { descriptor } = parse(source("panels/" + filename), { filename });
const script = compileScript(descriptor, { id: "settings", inlineTemplate: true });
const snapshot = (phase: string) => ({
  phase, enabled: phase !== "disabled", running: phase === "listening", deviceName: "Living room", error: null,
});
type Status = ReturnType<typeof snapshot>;

const fixture = (initial: Status, language = "English") => {
  const writes: boolean[] = [];
  const names: string[] = [];
  const listeners = new Set<(event: { payload: Status }) => void>();
  const backend = {
    current: initial,
    subscribe: Promise.resolve(),
    read: async () => backend.current,
    save: async (enabled: boolean): Promise<Status> => ({
      ...snapshot(enabled ? "listening" : "disabled"), deviceName: backend.current.deviceName,
    }),
    rename: async (name: string): Promise<Status> => ({ ...backend.current, deviceName: name }),
  };
  const invoke = async (command: string, payload?: { enabled: boolean; name: string }) => {
    if (command === "get_remote_control_status") return { enabled: true, connectedDevices: 0 };
    if (command === "get_cast_receiver_status") return backend.read();
    if (command === "set_cast_receiver_name") {
      names.push(payload!.name);
      backend.current = await backend.rename(payload!.name);
      return backend.current;
    }
    assert.equal(command, "set_cast_receiver_enabled");
    writes.push(payload!.enabled);
    backend.current = await backend.save(payload!.enabled);
    return backend.current;
  };
  const listen = async (event: string, handler: (event: { payload: Status }) => void) => {
    assert.equal(event, "cast-receiver-status");
    await backend.subscribe;
    listeners.add(handler);
    return () => listeners.delete(handler);
  };
  const toast = load(source("composables/useAppToast.ts"), {
    vue, "../i18n": i18n,
  }) as typeof import("../src/composables/useAppToast.ts");
  const api = {
    vue, "@tauri-apps/api/core": { invoke }, "@tauri-apps/api/event": { listen }, "./useAppToast": toast,
  };
  const panel = (load(script.content, {
    ...api, "../i18n": i18n, "../mock/settings": settings,
    "../composables/useCastReceiverSettings": load(source("composables/useCastReceiverSettings.ts"), api),
    "../composables/useResolverSettings": { useResolverSettings: () => ({}) },
    "../composables/useRemoteControlQrDialog": load(source("composables/useRemoteControlQrDialog.ts"), api),
    "../components/RemoteControlQrDialog.vue": { default: () => null },
    "../composables/useSettingsPanel": {
      useSettingsPanel: () => ({
        isLoading: vue.ref(true), selectedShaderFiles: vue.ref([]),
        settingGroups: vue.ref([{ items: [{ label: "LANGUAGE", value: language }] }]),
      }),
    },
  }) as { default: vue.Component }).default;
  const open = () => {
    const root = element("root");
    const app = createRenderer(element("body")).createApp(panel);
    app.mount(root);
    const nodes = () => descendants(root);
    const switchInput = () => {
      const input = nodes().find(node => node.tag === "input" && node.props.role === "switch");
      assert.ok(input);
      return input;
    };
    const control = () => switchInput().props;
    const nameInput = () => nodes().find(node => node.props.id === "receiver-name");
    const nameField = () => nameInput()?.props;
    const nameRow = () => descendants(nameInput()!.parent!);
    const blur = () => (nameField()!.onBlur as () => void)();
    return {
      control, switchInput, nameField, blur,
      nameRowText: () => nameRow().map(node => node.text).join(" "),
      hasNameButton: () => nameRow().some(node => node.tag === "button"),
      edit: (value: string) => (nameField()!.onInput as (event: unknown) => void)({ target: { value } }),
      nameKey: (key: string, isComposing = false) => {
        const handlers = nameField()!.onKeydown as ((event: unknown) => void)[];
        for (const handler of handlers) handler({ key, isComposing, target: { blur } });
      },
      toggle: (checked: boolean) => (control().onChange as (event: unknown) => void)({ target: { checked } }),
      enter: () => (control().onKeydown as (event: unknown) => void)({ key: "Enter", preventDefault() {} }),
      text: () => nodes().map(node => node.text).join(" "),
      retry: () => (nodes().find(node => node.text === "Retry")!.props.onClick as () => void)(),
      close: () => app.unmount(),
    };
  };
  const emit = (phase: string) => listeners.forEach(handler => handler({ payload: snapshot(phase) }));
  return { open, backend, writes, names, listeners, emit, useAppToast: toast.useAppToast };
};

for (const android of [false, true]) {
  test((android ? "Android" : "desktop") + " saves the receiver name on blur without changing the switch", async t => {
    t.mock.getter(navigator, "userAgent", () => android ? "Android" : "Macintosh");
    const f = fixture(snapshot(android ? "listening" : "disabled"), android ? "简体中文" : "English");
    const page = f.open();
    await settle();
    if (!android) {
      assert.equal(page.nameField(), undefined);
      page.toggle(true);
      await settle();
    }
    assert.ok(page.nameRowText().includes(android ? "正在广播" : "Discoverable as"));
    assert.equal(page.nameField()?.autofocus, undefined);
    assert.equal(page.hasNameButton(), false);
    assert.equal(page.nameField()?.["aria-label"], android ? "接收端名称" : "Receiver name");
    assert.equal(page.nameField()?.value, "Living room");
    assert.doesNotMatch(page.text(), /Living room|Receiver name|接收端名称/);
    page.edit("  客厅 & 电视  ");
    f.emit("sending");
    await vue.nextTick();
    assert.equal(page.nameField()?.value, "  客厅 & 电视  ");
    assert.equal(page.hasNameButton(), false);
    assert.deepEqual(f.names, []);
    page.blur();
    await settle();
    assert.equal(page.nameField()?.value, "客厅 & 电视");
    assert.deepEqual(f.names, ["客厅 & 电视"]);
    assert.deepEqual(f.writes, android ? [] : [true]);
    page.close();
    const reopened = f.open();
    await settle();
    assert.equal(reopened.nameField()?.value, "客厅 & 电视");
    reopened.close();
  });

  test((android ? "Android" : "desktop") + " shows the saved preference and persists a toggle on its own", async t => {
    t.mock.getter(navigator, "userAgent", () => android ? "Linux Android" : "Macintosh");
    const f = fixture(snapshot(android ? "listening" : "disabled"), android ? "简体中文" : "English");
    const page = f.open();
    assert.equal(page.control().disabled, true);
    await settle();
    assert.equal(page.control().checked, android);
    assert.equal(page.control()["aria-label"], android ? "投屏接收（DLNA）" : "DLNA Receiver");
    assert.deepEqual(f.writes, []);
    page.toggle(!android);
    await settle();
    assert.deepEqual(f.writes, [!android]);
    assert.equal(page.control().checked, !android);
    page.close();
    assert.equal(f.listeners.size, 0);
    const reopened = f.open();
    await settle();
    assert.equal(reopened.control().checked, !android);
    assert.equal(f.listeners.size, 1);
    reopened.close();
  });
}

test("only the receiver switch is inside the clickable label", async () => {
  const page = fixture(snapshot("listening")).open();
  await settle();
  const label = page.switchInput().parent!;
  assert.equal(label.tag, "label");
  assert.ok(label.children.some(node => node.props.class === "panel__toggle-track"));
  assert.ok(!descendants(label).some(node => node.text.trim()));
  assert.notEqual(label.parent?.tag, "label");
  page.close();
});

test("sending and network loss preserve the preference, and a delayed save cannot hide a live announcement", async () => {
  const f = fixture(snapshot("disabled"), "简体中文");
  const save = Promise.withResolvers<Status>();
  f.backend.save = () => save.promise;
  const page = f.open();
  await settle();
  page.toggle(true);
  await vue.nextTick();
  assert.equal(page.control().disabled, true);
  f.emit("listening");
  save.resolve(snapshot("starting"));
  await settle();
  assert.match(page.text(), /正在广播/);
  assert.equal(page.nameField()?.value, "Living room");
  for (const [phase, text] of [["sending", "已暂停接收"], ["noNetwork", "等待连接局域网"], ["error", "正在重试"]]) {
    f.emit(phase);
    await vue.nextTick();
    assert.equal(page.control().checked, true);
    assert.equal(page.control().disabled, false);
    assert.ok(page.text().includes(text));
    assert.ok(!page.text().includes("正在广播"));
  }
  assert.deepEqual(f.writes, [true]);
  page.close();
});

test("load failure allows retry and a failed save rolls back the switch without exposing backend details", async () => {
  const f = fixture(snapshot("listening"));
  f.backend.read = async () => { throw Error("private data"); };
  const page = f.open();
  await settle();
  assert.equal(page.control().disabled, true);
  f.backend.read = async () => f.backend.current;
  page.retry();
  await settle();
  assert.equal(page.control().checked, true);
  f.backend.save = async () => { throw Error("private data"); };
  page.toggle(false);
  await settle();
  assert.equal(page.control().checked, true);
  assert.match(page.text(), /Could not save/);
  assert.doesNotMatch(page.text(), /private data/);
  page.close();
});

test("Enter changes the saved preference during outbound casting without claiming to be discoverable", async () => {
  const f = fixture(snapshot("sending"));
  f.backend.save = async enabled => snapshot(enabled ? "sending" : "disabled");
  const page = f.open();
  await settle();
  page.enter();
  await settle();
  assert.equal(page.control().checked, false);
  page.enter();
  await settle();
  assert.deepEqual(f.writes, [false, true]);
  assert.equal(page.control().checked, true);
  assert.match(page.text(), /Receiving paused/);
  assert.doesNotMatch(page.text(), /Discoverable/);
  f.emit("listening");
  await vue.nextTick();
  assert.match(page.text(), /Discoverable/);
  page.close();
});

test("leaving settings while subscription is pending releases the late listener", async () => {
  const f = fixture(snapshot("listening"));
  const pending = Promise.withResolvers<void>();
  f.backend.subscribe = pending.promise;
  f.open().close();
  pending.resolve();
  await settle();
  assert.equal(f.listeners.size, 0);
  assert.deepEqual(f.writes, []);
});

test("unchanged and cancelled names skip saving, and Enter respects IME composition", async () => {
  const f = fixture(snapshot("listening"));
  const page = f.open();
  await settle();
  page.blur();
  page.edit("  Living room  ");
  page.blur();
  await vue.nextTick();
  assert.equal(page.nameField()?.value, "Living room");
  page.edit("Office");
  page.nameKey("Escape");
  page.blur();
  await vue.nextTick();
  assert.equal(page.nameField()?.value, "Living room");
  page.edit("客厅");
  page.nameKey("Enter", true);
  assert.deepEqual(f.names, []);
  page.nameKey("Enter");
  await settle();
  assert.deepEqual(f.names, ["客厅"]);
  page.close();
});

test("a switch click that blurs the name waits for the rename before toggling", async () => {
  const f = fixture(snapshot("listening"));
  const save = Promise.withResolvers<Status>();
  f.backend.rename = () => save.promise;
  const page = f.open();
  await settle();
  page.edit("Office");
  page.blur();
  await vue.nextTick();
  assert.equal(page.control().disabled, false);
  page.toggle(false);
  assert.deepEqual(f.writes, []);
  save.resolve({ ...snapshot("listening"), deviceName: "Office" });
  await settle();
  assert.deepEqual(f.writes, [false]);
  assert.equal(page.control().checked, false);
  assert.equal(f.backend.current.deviceName, "Office");
  page.close();
});

test("leaving settings with an unsaved name commits it once even without a blur event", async () => {
  const f = fixture(snapshot("listening"));
  const page = f.open();
  await settle();
  page.edit("Office");
  page.close();
  await settle();
  assert.deepEqual(f.names, ["Office"]);
});

test("toggling after a failed rename keeps the error and does not advertise or resubmit the draft", async t => {
  const f = fixture(snapshot("listening"));
  const scope = vue.effectScope();
  t.after(() => scope.stop());
  const toast = scope.run(f.useAppToast)!;
  const save = Promise.withResolvers<Status>();
  f.backend.rename = () => save.promise;
  const page = f.open();
  await settle();
  page.edit("Office");
  page.blur();
  page.toggle(false);
  save.reject(Error("private data"));
  await settle();
  assert.equal(page.control().checked, false);
  assert.match(page.text(), /Could not save the receiver name/);
  page.toggle(true);
  await settle();
  assert.equal(page.nameField()?.value, "Office");
  assert.equal(page.nameField()?.["aria-describedby"], "receiver-save-error");
  assert.match(page.text(), /Could not save the receiver name/);
  assert.match(page.text(), /Discoverable as\s+Living room/);
  assert.doesNotMatch(page.nameRowText(), /Discoverable as/);
  assert.equal(f.backend.current.deviceName, "Living room");
  page.close();
  await settle();
  assert.deepEqual(f.names, ["Office"]);
  assert.equal(toast.value, "");
});

test("a failed toggle and a failed rename can be cleared independently", async () => {
  const f = fixture(snapshot("listening"));
  f.backend.save = f.backend.rename = async () => { throw Error("private data"); };
  const page = f.open();
  await settle();
  page.edit("Office");
  page.blur();
  await settle();
  page.toggle(false);
  await settle();
  assert.match(page.text(), /Could not save the receiver setting/);
  assert.match(page.text(), /Could not save the receiver name/);
  page.nameKey("Escape");
  await vue.nextTick();
  assert.equal(page.nameField()?.value, "Living room");
  assert.doesNotMatch(page.text(), /Could not save the receiver name/);
  assert.match(page.text(), /Could not save the receiver setting/);
  page.close();
});

for (const blur of [true, false]) {
  test(`a failed ${blur ? "blur" : "unmount"} save notifies the user after leaving settings`, async t => {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    const f = fixture(snapshot("listening"), blur ? "English" : "简体中文");
    const scope = vue.effectScope();
    t.after(() => scope.stop());
    const toast = scope.run(f.useAppToast)!;
    const save = Promise.withResolvers<Status>();
    f.backend.rename = () => save.promise;
    const page = f.open();
    await settle();
    page.edit("Office");
    if (blur) page.blur();
    page.close();
    assert.equal(toast.value, "");
    save.reject(Error("private data"));
    await settle();
    assert.deepEqual(f.names, ["Office"]);
    assert.equal(toast.value, blur ? "Could not save the receiver name. Try again." : "无法保存接收端名称，请重试。");
    t.mock.timers.tick(5000);
    assert.equal(toast.value, "");
  });
}

test("receiver names are validated by code point and failed saves preserve the draft", async () => {
  const f = fixture(snapshot("listening"));
  const page = f.open();
  await settle();
  for (const invalid of ["  ", "A\u0000B", "电视".repeat(33), "A\ufffeB"]) {
    page.edit(invalid);
    await vue.nextTick();
    assert.equal(page.nameField()?.["aria-invalid"], true);
    assert.match(page.text(), /1–64/);
    page.blur();
  }
  assert.deepEqual(f.names, []);
  const name = "📺".repeat(64);
  page.edit(name);
  const save = Promise.withResolvers<Status>();
  f.backend.rename = () => save.promise;
  page.blur();
  page.blur();
  await vue.nextTick();
  assert.equal(page.nameField()?.disabled, true);
  assert.deepEqual(f.names, [name]);
  save.reject(Error("private data"));
  await settle();
  assert.match(page.text(), /Could not save the receiver name/);
  assert.doesNotMatch(page.text(), /private data/);
  assert.equal(page.nameField()?.value, name);
  assert.equal(page.control().disabled, false);
  assert.equal(page.nameField()?.disabled, false);
  f.backend.rename = async deviceName => ({ ...snapshot("listening"), deviceName });
  page.blur();
  await settle();
  assert.deepEqual(f.names, [name, name]);
  assert.doesNotMatch(page.text(), /Could not save/);
  page.close();
});
