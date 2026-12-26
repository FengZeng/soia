import assert from "node:assert/strict";
import test from "node:test";
import { setImmediate as settle } from "node:timers/promises";
import * as vue from "vue";
import { compileScript, parse } from "vue/compiler-sfc";
import { createRenderer, descendants, element, load, source } from "./vueRenderer.ts";
import type { ResolverSettingsState } from "../src/composables/useResolverSettings.ts";

const fallback = "Leave blank to search PATH for yt-dlp";
const path = "/opt/homebrew/bin/yt-dlp";
const server = { instanceId: "test", address: "http://192.168.1.3:9800", auth: "none", name: "Test NAS" } as const;
const serverLabel = "192.168.1.3:9800";
const saved = { ...server, discovered: true, route: "default" };

const filename = "ResolverSettings.vue";
const { descriptor } = parse(source("components/" + filename), { filename });
const script = compileScript(descriptor, { id: "resolver", inlineTemplate: true });
const select = compileScript(parse(source("components/CustomSelect.vue")).descriptor, { id: "select", inlineTemplate: true });
const component = (load(script.content, {
  // The test renderer has no browser layout, DOM listeners or native text directives.
  vue: { ...vue, vModelText: {} },
  "./CustomSelect.vue": load(select.content, {
    vue: { ...vue, onMounted() {}, onBeforeUnmount() {}, nextTick() {} },
  }),
}) as { default: vue.Component }).default;

async function fixture({ mobile = false, localPaths = [] as string[], found = [] as unknown, remote = false } = {}) {
  const calls: { command: string; args: Record<string, unknown> }[] = [];
  const localPrefs = { mode: mobile ? "off" : "local", servers: [], selected: null };
  const remotePrefs = { mode: "remote", servers: [saved], selected: server.instanceId };
  const responses: Record<string, unknown> = {
    resolver_settings: { ...(remote ? remotePrefs : localPrefs), localPaths },
    discover_resolvers: found,
    select_resolver: { status: "selected", prefs: remotePrefs, oldTokenRetained: false },
    set_resolver_mode: { ...remotePrefs, mode: localPrefs.mode },
    reset_resolvers: { prefs: localPrefs, cleanupIncomplete: false },
  };
  const invoke = async (command: string, args: Record<string, unknown>) => {
    calls.push({ command, args });
    return responses[command];
  };
  const { useResolverSettings } = load(source("composables/useResolverSettings.ts"), {
    vue, "@tauri-apps/api/core": { invoke },
    "@tauri-apps/plugin-dialog": { confirm: async () => false },
    "../i18n": { translateSettingsText: (_locale: string, value: string) => value },
  }) as typeof import("../src/composables/useResolverSettings.ts");
  const item = vue.ref({ label: "SOIA_YTDL_PATH", type: "path" as const, value: "", placeholder: fallback });
  let state!: ResolverSettingsState;
  const root = element("root");
  const body = element("body");
  const app = createRenderer(body).createApp({
    setup() {
      state = vue.reactive(useResolverSettings(mobile, () => "en", item));
      return () => vue.h(component, { resolver: state, label: "Video Download Tool (yt-dlp)", invalid: false });
    },
  });
  app.mount(root);
  await settle();
  const input = () => descendants(root).find(el => el.tag === "input")!.props;
  const picker = () => descendants(root).find(el => el.props["aria-label"] === "Choose yt-dlp or a network service");
  const options = () => descendants(body).filter(el => el.props.role === "option");
  const type = (value: string) => (input().onInput as Function)({ target: { value } });
  return { state, calls, responses, item, root, input, picker, options, type, close: () => app.unmount() };
}

test("no candidates show the original PATH prompt, one shows a hint without a dropdown", async () => {
  for (const [paths, found, expected] of [
    [[], [], fallback],
    [[path], [], path],
    [[], [server], serverLabel],
  ] as const) {
    const f = await fixture({ localPaths: [...paths], found });
    assert.equal(f.input().placeholder, expected);
    assert.equal(f.input().value, "");
    assert.equal(f.picker(), undefined);
    assert.equal(f.item.value.value, "");
    assert.equal(f.state.active, undefined);
    assert.deepEqual(f.calls.map(c => c.command), ["resolver_settings", "discover_resolvers"]);
    f.close();
  }
});

test("the standard dropdown lists single-line paths and endpoints, and selecting a path commits it", async () => {
  const second = "/usr/local/bin/yt-dlp";
  const f = await fixture({ localPaths: [path, second], found: [server] });
  const picker = f.picker()!;
  assert.ok(picker);
  assert.match(String(f.input().class), /panel__custom-select-trigger/);
  assert.ok(descendants(picker).some(el => el.tag === "path" && el.props.d === "M2.25 4.5L6 8.25L9.75 4.5"));
  (picker.props.onClick as Function)(new Event("click"));
  await vue.nextTick();
  assert.deepEqual(f.options().map(o => o.text), [path, second, serverLabel]);
  assert.ok(f.options().every(o => String(o.props.class).includes("panel__custom-select-option--single-line")));
  assert.equal(f.options()[2].props.title, server.address);
  assert.equal(f.options()[0].props["aria-selected"], true);
  (f.options()[1].props.onClick as Function)();
  await vue.nextTick();
  assert.equal(f.item.value.value, second);
  assert.equal(f.input().value, second);
  f.type("");
  (f.input().onBlur as Function)();
  await vue.nextTick();
  assert.equal(f.item.value.value, "");
  assert.equal(f.input().placeholder, path);
  f.close();
});

test("compact endpoint labels keep the full HTTPS address for connection tests", async () => {
  const address = "https://media-server.local:443/resolver";
  const f = await fixture({ localPaths: [path], found: [{ ...server, address }] });
  (f.picker()!.props.onClick as Function)(new Event("click"));
  await vue.nextTick();
  assert.equal(f.options()[1].text, "media-server.local:443");
  (f.options()[1].props.onClick as Function)();
  await settle();
  assert.equal((f.calls[2].args.target as { address: string }).address, address);
  f.close();
});

test("clicking a lone server hint allows editing without opting into remote playback", async () => {
  const f = await fixture({ found: [server] });
  (f.input().onFocus as Function)();
  (f.input().onClick as Function | undefined)?.();
  await settle();
  assert.equal(f.state.active, undefined);
  assert.equal(f.input().disabled, false);
  f.type(path);
  (f.input().onBlur as Function)();
  await settle();
  assert.equal(f.item.value.value, path);
  assert.deepEqual(f.calls.map(c => c.command), ["resolver_settings", "discover_resolvers"]);
  f.close();
});

test("Enter confirms the lone server hint without extra controls or IME activation", async () => {
  const f = await fixture({ found: [server] });
  const pressEnter = async (isComposing: boolean) => {
    const handlers = f.input().onKeydown;
    for (const handler of Array.isArray(handlers) ? handlers : [handlers]) {
      await handler({ key: "Enter", isComposing, preventDefault() {} });
    }
    await settle();
  };
  (f.input().onFocus as Function)();
  assert.match(String(f.input().title), /Press Enter/);
  await pressEnter(true);
  assert.equal(f.calls.length, 2);
  await pressEnter(false);
  (f.input().onBlur as Function)();
  await vue.nextTick();
  assert.deepEqual(f.calls.slice(2), [{
    command: "select_resolver",
    args: {
      target: { address: server.address, instanceId: "test", auth: "none", discovered: true },
      replace: false, token: null,
    },
  }]);
  assert.equal(f.state.active?.instanceId, "test");
  assert.equal(f.state.editingServer, false);
  assert.equal(f.input().value, serverLabel);
  assert.equal(descendants(f.root).filter(el => el.tag === "button").length, 0);
  assert.equal(f.item.value.value, "");
  (f.input().onFocus as Function)();
  (f.input().onClick as Function | undefined)?.();
  assert.equal(f.calls.length, 3, "editing the active address must not reconnect");
  f.close();
});

test("returning to local yt-dlp changes the playback mode and leaves saved credentials alone", async () => {
  const f = await fixture({ remote: true, localPaths: [path], found: [server] });
  assert.equal(f.state.choices.length, 2);
  assert.equal(f.input().value, serverLabel);
  (f.input().onFocus as Function)();
  await vue.nextTick();
  assert.equal(f.input().value, server.address);
  (f.input().onBlur as Function)();
  await vue.nextTick();
  assert.equal(f.input().value, serverLabel);
  await f.state.choose(path);
  assert.deepEqual(f.calls.at(-1), { command: "set_resolver_mode", args: { mode: "local" } });
  assert.equal(f.state.active, undefined);
  assert.equal(f.item.value.value, path);
  f.close();
});

test("an offline saved service does not add a dropdown or overwrite the local path", async () => {
  const f = await fixture({ remote: true, localPaths: [path] });
  assert.equal(f.input().value, serverLabel);
  assert.equal(f.picker(), undefined);
  f.type("");
  await (f.input().onBlur as Function)();
  assert.equal(f.state.active, undefined);
  assert.equal(f.input().placeholder, path);
  assert.equal(f.item.value.value, "");
  assert.equal(f.picker(), undefined);
  f.close();
});

test("choosing a network service keeps the separate local executable for downloads", async () => {
  const f = await fixture({ localPaths: [path], found: [server] });
  f.type("/manual/yt-dlp");
  await f.state.commitPath();
  await f.state.choose(server.address);
  assert.equal(f.state.active?.address, server.address);
  assert.equal(descendants(f.root).filter(el => el.tag === "button").length, 1);
  assert.equal(f.calls.length, 3);
  assert.equal(f.input().value, serverLabel);
  assert.equal(f.item.value.value, "/manual/yt-dlp");
  f.close();
});

test("a manually entered address is selected on Enter and never stored as an executable", async () => {
  const f = await fixture({ localPaths: [path] });
  f.type("192.168.1.3");
  (f.input().onBlur as Function)();
  assert.equal(f.calls.length, 2);
  await f.state.submit();
  assert.deepEqual(f.calls[2].args, { target: { address: "192.168.1.3" }, replace: false, token: null });
  assert.equal(f.state.active?.address, server.address);
  assert.equal(f.item.value.value, "");
  f.close();
});

test("mobile prompts only for missing credentials and binds them to the verified server", async () => {
  const f = await fixture({ mobile: true, localPaths: [path] });
  assert.deepEqual(f.state.choices, []);
  f.type("192.168.1.3");
  const protectedServer = { ...saved, auth: "token", discovered: false };
  f.responses.select_resolver = { status: "tokenRequired", server: protectedServer };
  await f.state.submit();
  assert.equal(f.calls[2].args.token, null);
  assert.equal(f.state.active, undefined);
  assert.ok(descendants(f.root).some(el => el.props.type === "password"));
  f.state.token = "test-token";
  await f.state.submit();
  assert.deepEqual(f.calls[3].args, { target: protectedServer, token: "test-token", replace: false });
  assert.ok(f.state.error);
  f.type("192.168.1.99");
  assert.equal(f.state.challenge, undefined);
  assert.equal(f.state.token, "");
  assert.equal(f.item.value.value, "");
  f.close();
});

test("rejecting a changed endpoint keeps the current selection", async () => {
  const changed = { ...server, address: "http://192.168.1.99:9800" };
  const f = await fixture({ remote: true, found: [changed] });
  f.responses.select_resolver = { status: "confirmChange", server: changed };
  await f.state.choose(changed.address);
  assert.equal(f.calls.length, 3);
  assert.equal(f.state.active?.address, server.address);
  assert.equal(f.input().value, serverLabel);
  f.close();
});

test("a keyring cleanup warning does not undo a successful switch", async () => {
  const f = await fixture({ localPaths: [path], found: [server] });
  f.responses.select_resolver = {
    status: "selected", oldTokenRetained: true,
    prefs: { mode: "remote", servers: [saved], selected: server.instanceId },
  };
  await f.state.choose(server.address);
  assert.equal(f.input().value, serverLabel);
  assert.match(f.state.error, /old access token/);
  f.close();
});

test("a reset clears the active resolver even if some tokens could not be removed", async () => {
  const f = await fixture({ remote: true, localPaths: [path] });
  f.responses.reset_resolvers = { prefs: { mode: "local", servers: [], selected: null }, cleanupIncomplete: true };
  await f.state.reset();
  assert.equal(f.state.active, undefined);
  assert.equal(f.input().placeholder, path);
  assert.match(f.state.error, /access tokens may remain/);
  f.close();
});

test("a rollback warning keeps the previous resolver visible", async () => {
  const next = { ...server, instanceId: "other", address: "http://192.168.1.4:9800" };
  const f = await fixture({ remote: true, found: [server, next] });
  f.responses.select_resolver = Promise.reject("resolver:rollback");
  await f.state.choose(next.address);
  assert.equal(f.state.active?.address, server.address);
  assert.match(f.state.error, /new access token/);
  f.close();
});

test("a failed selection keeps the existing local path and shows a connection error", async () => {
  const f = await fixture({ found: [server], localPaths: [path] });
  f.responses.select_resolver = Promise.reject("resolver:unreachable");
  await f.state.choose(server.address);
  assert.equal(f.state.active, undefined);
  assert.equal(f.state.selected, path);
  assert.match(f.state.error, /Cannot reach/);
  assert.equal(f.state.busy, false);
  f.close();
});

test("late discovery and credential prompts cannot overwrite a new path", async () => {
  const scan = Promise.withResolvers<unknown>();
  const selection = Promise.withResolvers<unknown>();
  const f = await fixture({ found: scan.promise });
  f.responses.select_resolver = selection.promise;
  f.type(server.address);
  const pending = f.state.submit();
  f.type(path);
  scan.resolve([server]);
  selection.resolve({ status: "tokenRequired", server: { ...saved, auth: "token" } });
  await pending;
  await settle();
  assert.equal(f.state.challenge, undefined);
  assert.equal(f.input().value, path);
  f.close();
  assert.equal(f.item.value.value, path);
});
