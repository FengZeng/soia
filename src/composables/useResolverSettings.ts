import { computed, onBeforeUnmount, onMounted, ref, type Ref, type UnwrapRef } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { confirm } from "@tauri-apps/plugin-dialog";
import type { PathSettingItem } from "../mock/settings";
import type { SettingsLocale } from "../i18n";
import { translateSettingsText } from "../i18n";

type ResolverMode = "off" | "local" | "remote" | "auto";
type Found = { instanceId: string; address: string; auth: "none" | "token" };
type Server = Found & { discovered: boolean };
type Preferences = { mode: ResolverMode; servers: Server[]; selected: string | null };
type Choice = { value: string; label: string; server?: Found };
type Target = { address: string } | Server;
type Selection =
  | { status: "selected"; prefs: Preferences; oldTokenRetained: boolean }
  | { status: "tokenRequired" | "confirmChange"; server: Server };

const messages: Record<string, string> = {
  address: "Enter a LAN IPv4 address or hostname.",
  unreachable: "Cannot reach YtResolver. Check the server address and LAN connection.",
  resolution_timeout: "YtResolver timed out. Try again later.",
  incompatible: "This server does not support YtResolver API v1.",
  identity: "Server identity or authentication changed. Add it again to confirm.",
  source_forbidden: "YtResolver denied this device access.",
  unauthorized: "Enter a valid access token for this server.",
  route_forbidden: "YtResolver has no usable default network route.",
  keyring: "Cannot access the system credential store.",
  settings: "Cannot read or save resolver settings.",
  rollback: "Could not save resolver settings or remove the new access token.",
};

export type ResolverSettingsState = UnwrapRef<ReturnType<typeof useResolverSettings>>;

function serverLabel(address: string) {
  try {
    const url = new URL(address);
    const port = url.port || (url.protocol === "https:" ? "443" : "80");
    return url.hostname + ":" + port;
  } catch {
    return address;
  }
}

export function useResolverSettings(
  mobile: boolean,
  locale: () => SettingsLocale,
  pathItem: Readonly<Ref<PathSettingItem | undefined>>,
) {
  const tr = (s: string) => translateSettingsText(locale(), s);
  const initial = mobile ? "off" : "local";
  const prefs = ref<Preferences>({ mode: initial, servers: [], selected: null });
  const localPaths = ref<string[]>([]);
  const found = ref<Found[]>([]);
  const local = computed(() => mobile ? "" : pathItem.value?.value ?? "");
  const choices = computed(() => {
    const items: Choice[] = localPaths.value.map(value => ({ value, label: value }));
    if (local.value && !localPaths.value.includes(local.value) && !pathItem.value?.validationMessage) {
      items.push({ value: local.value, label: local.value });
    }
    // An offline saved server must not add a dropdown to a single detected path.
    for (const server of found.value) {
      items.push({ value: server.address, label: serverLabel(server.address), server });
    }
    return items;
  });
  const active = computed(() => {
    const hasLocal = local.value ? !pathItem.value?.validationMessage : !!localPaths.value.length;
    if (prefs.value.mode === "remote" || (prefs.value.mode === "auto" && !hasLocal)) {
      return prefs.value.servers.find(s => s.instanceId === prefs.value.selected);
    }
  });
  const selected = computed(() => active.value?.address ?? (local.value || localPaths.value[0] || ""));
  const suggestion = computed(() => choices.value.length === 1 ? choices.value[0] : undefined);
  const placeholder = computed(() => suggestion.value?.label ?? localPaths.value[0]
    ?? (choices.value.length ? tr("Select a YtResolver server") : tr(pathItem.value?.placeholder ?? "")));

  // Keep unconfirmed addresses and tokens out of the local executable setting.
  const address = ref<string>();
  const suggestedServer = computed(() => address.value === undefined && !active.value && !local.value
    ? suggestion.value?.server : undefined);
  const suggestionHint = computed(() => suggestedServer.value ? tr("Press Enter to use this server.") : undefined);
  const value = computed(() => address.value ?? active.value?.address ?? local.value);
  const displayValue = computed(() => address.value === undefined && active.value
    ? serverLabel(active.value.address) : value.value);
  const editingServer = computed(() => {
    const text = address.value?.trim();
    return !!text && (mobile || /^https?:/i.test(text)
      || /^(?:[\w.-]+:\d+|(?:\d+\.){3}\d+|[\w.-]+\.local)(?:\/|$)/i.test(text));
  });
  const challenge = ref<{ server: Server; replace: boolean }>();
  const token = ref("");
  const busy = ref(false);
  const error = ref("");
  let generation = 0;

  async function run<T>(call: () => Promise<T>, done: (value: T) => void | Promise<void>) {
    const id = ++generation;
    busy.value = true;
    error.value = "";
    try {
      const result = await call();
      if (id === generation) await done(result);
    } catch (e) {
      if (id === generation) {
        const key = String(e).replace(/^resolver:/, "");
        error.value = messages[key] ?? "YtResolver request failed.";
      }
    } finally {
      if (id === generation) busy.value = false;
    }
  }

  function draft(text?: string) {
    generation++;
    busy.value = false;
    address.value = text;
    challenge.value = undefined;
    token.value = "";
    error.value = "";
  }

  function load(settings: Preferences) {
    prefs.value = settings;
    draft();
  }

  function useLocal(path: string) {
    draft();
    const item = pathItem.value;
    if (!mobile && item && path !== item.value) {
      item.value = path;
      item.validationMessage = undefined;
    }
    if (prefs.value.mode !== initial) {
      return run(() => invoke<Preferences>("set_resolver_mode", { mode: initial }), load);
    }
  }

  function commitPath() {
    if (address.value === undefined || editingServer.value) return;
    const path = address.value.trim();
    return useLocal(!path && active.value ? local.value : path);
  }

  function select(target: Target, replace = false, secret: string | null = null): Promise<void> {
    return run(() => invoke<Selection>("select_resolver", { target, replace, token: secret }), async result => {
      if (result.status === "selected") {
        load(result.prefs);
        if (result.oldTokenRetained) error.value = "Server selected. Could not remove the old access token.";
        return;
      }
      const server = result.server;
      if (result.status === "confirmChange") {
        const id = generation;
        const ok = await confirm(tr("Replace the saved address and authentication for this instance?"));
        if (id !== generation) return;
        if (!ok) return draft();
        return select(server, true);
      }
      address.value = server.address;
      challenge.value = { server, replace };
      if (secret) error.value = messages.unauthorized;
    });
  }

  function choose(value: string) {
    if (busy.value) return;
    const choice = choices.value.find(item => item.value === value);
    if (!choice) return;
    if (!choice.server) return useLocal(choice.value);
    draft();
    const { address, instanceId, auth } = choice.server;
    return select({ address, instanceId, auth, discovered: true });
  }

  function submit() {
    if (busy.value) return;
    if (challenge.value) {
      if (!token.value) return;
      const secret = token.value;
      token.value = "";
      return select(challenge.value.server, challenge.value.replace, secret);
    }
    if (address.value === undefined) {
      if (active.value) return select(active.value);
      if (suggestedServer.value) return choose(suggestedServer.value.address);
      if (!mobile && !local.value && prefs.value.mode === "off") return useLocal("");
      return;
    }
    if (!editingServer.value) return commitPath();
    const input = address.value.trim();
    const saved = prefs.value.servers.find(s => s.address === input);
    return select(saved ?? { address: input });
  }

  function reset() {
    draft();
    return run(() => invoke<{ prefs: Preferences; cleanupIncomplete: boolean }>("reset_resolvers"), result => {
      load(result.prefs);
      if (result.cleanupIncomplete) error.value = "Resolver settings reset. Some access tokens may remain in system storage.";
    });
  }

  onMounted(() => {
    void run(() => invoke<Preferences & { localPaths: string[] }>("resolver_settings"), settings => {
      localPaths.value = mobile ? [] : settings.localPaths;
      load(settings);
    });
    // LAN discovery takes a few seconds. Never block or replace an edit while waiting.
    void invoke<Found[]>("discover_resolvers").then(items => {
      found.value = items;
    }).catch(() => { /* Local paths and manual server entry still work without mDNS. */ });
  });
  onBeforeUnmount(() => {
    commitPath();
    generation++;
    token.value = "";
  });
  return { tr, active, choices, selected, placeholder, value, displayValue, editingServer,
    challenge, token, busy, error, draft, commitPath, suggestionHint, useLocal, submit, choose, reset };
}
