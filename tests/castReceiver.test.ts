import assert from "node:assert/strict";
import test from "node:test";
import { setImmediate as settle } from "node:timers/promises";
import * as vue from "vue";
import { compileScript, parse } from "vue/compiler-sfc";
import { createRenderer, descendants, element, load, source } from "./vueRenderer.ts";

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
  const api = { vue, "@tauri-apps/api/core": { invoke }, "@tauri-apps/api/event": { listen } };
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
    const control = () => {
      const input = nodes().find(node => node.tag === "input" && node.props.role === "switch");
      assert.ok(input);
      return input.props;
    };
    const nameField = () => nodes().find(node => node.props.id === "receiver-name")?.props;
    return {
      control, nameField,
      edit: (value: string) => (nameField()!.onInput as (event: unknown) => void)({ target: { value } }),
      saveDisabled: () => nodes().find(node => node.props.type === "submit")!.props.disabled,
      submit: () => (nodes().find(node => node.tag === "form")!.props.onSubmit as (event: unknown) => void)({ preventDefault() {} }),
      toggle: (checked: boolean) => (control().onChange as (event: unknown) => void)({ target: { checked } }),
      enter: () => (control().onKeydown as (event: unknown) => void)({ key: "Enter", preventDefault() {} }),
      text: () => nodes().map(node => node.text).join(" "),
      retry: () => (nodes().find(node => node.text === "Retry")!.props.onClick as () => void)(),
      close: () => app.unmount(),
    };
  };
  const emit = (phase: string) => listeners.forEach(handler => handler({ payload: snapshot(phase) }));
  return { open, backend, writes, names, listeners, emit };
};

for (const android of [false, true]) {
  test((android ? "Android" : "desktop") + " edits the receiver name without changing the switch", async t => {
    t.mock.getter(navigator, "userAgent", () => android ? "Android" : "Macintosh");
    const f = fixture(snapshot(android ? "listening" : "disabled"), android ? "简体中文" : "English");
    const page = f.open();
    await settle();
    if (!android) {
      assert.equal(page.nameField(), undefined);
      page.toggle(true);
      await settle();
    }
    assert.ok(page.text().includes(android ? "接收端名称" : "Receiver name"));
    assert.equal(page.nameField()?.value, "Living room");
    assert.equal(page.saveDisabled(), true);
    page.edit("  客厅 & 电视  ");
    f.emit("sending");
    await vue.nextTick();
    assert.equal(page.nameField()?.value, "  客厅 & 电视  ");
    assert.equal(page.saveDisabled(), false);
    page.submit();
    await settle();
    assert.equal(page.nameField()?.value, "客厅 & 电视");
    assert.deepEqual(f.names, ["客厅 & 电视"]);
    assert.deepEqual(f.writes, android ? [] : [true]);
    page.close();
    const reopened = f.open();
    await settle();
    assert.equal(reopened.nameField()?.value, "客厅 & 电视");
    assert.match(reopened.text(), /客厅 & 电视/);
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
  assert.match(page.text(), /正在广播.*Living room/);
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

test("receiver names are validated by code point and failed saves preserve the draft", async () => {
  const f = fixture(snapshot("listening"));
  const page = f.open();
  await settle();
  for (const invalid of ["  ", "A\u0000B", "电视".repeat(33), "A\ufffeB"]) {
    page.edit(invalid);
    await vue.nextTick();
    assert.equal(page.saveDisabled(), true);
    assert.match(page.text(), /1–64/);
    page.submit();
  }
  assert.deepEqual(f.names, []);
  const name = "📺".repeat(64);
  page.edit(name);
  const save = Promise.withResolvers<Status>();
  f.backend.rename = () => save.promise;
  page.submit();
  page.submit();
  await vue.nextTick();
  assert.equal(page.control().disabled, true);
  assert.deepEqual(f.names, [name]);
  save.reject(Error("private data"));
  await settle();
  assert.match(page.text(), /Could not save the receiver name/);
  assert.doesNotMatch(page.text(), /private data/);
  assert.equal(page.nameField()?.value, name);
  assert.equal(page.control().disabled, false);
  assert.equal(page.saveDisabled(), false);
  page.close();
});
