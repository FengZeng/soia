import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { computed, onBeforeUnmount, onMounted, ref, shallowRef } from "vue";

type ReceiverStatus = {
  enabled: boolean;
  deviceName: string;
  running: boolean;
  phase: "disabled" | "starting" | "listening" | "sending" | "background" |
    "noNetwork" | "error" | "settingsError" | "closed";
  error: string | null;
};

export const useCastReceiverSettings = () => {
  const status = shallowRef<ReceiverStatus | null>(null);
  const pending = ref<boolean | null>(null);
  const nameDraft = ref<string | null>(null);
  const renaming = ref(false);
  const error = ref("");
  let unlisten: UnlistenFn | undefined;
  let disposed = false;
  let revision = 0;

  // The preference stays on while sending, in the background or offline.
  const enabled = computed(() => pending.value ?? status.value?.enabled ?? false);
  const saving = computed(() => pending.value !== null || renaming.value);
  // Do not replace an in-progress edit when network or foreground status changes.
  const deviceName = computed(() => nameDraft.value ?? status.value?.deviceName ?? "");
  const nameInvalid = computed(() => {
    const name = deviceName.value.trim();
    return !name || Array.from(name).length > 64 || /[\p{Cc}\uFFFE\uFFFF]/u.test(name);
  });
  const canRename = computed(() => !!status.value && !saving.value && !nameInvalid.value &&
    deviceName.value.trim() !== status.value.deviceName);
  const online = computed(() =>
    !saving.value && status.value?.phase === "listening" && status.value.running,
  );
  const hint = computed(() => {
    if (saving.value) return "Saving...";
    switch (status.value?.phase) {
      case "sending": return "Receiving paused while casting to another device";
      case "background": return "Waiting for Soia to be in the foreground";
      case "noNetwork": return "Waiting for a local network";
      case "starting": return "Starting DLNA discovery…";
      case "listening": return online.value ? "Discoverable as" : "";
      case "error": return "DLNA discovery failed. Retrying…";
      default: return "";
    }
  });

  const applyStatus = (next: ReceiverStatus) => {
    if (next.phase === "settingsError") {
      status.value = null;
      error.value = "Could not load the receiver setting.";
      return;
    }
    if (!status.value) error.value = "";
    status.value = next;
  };

  const load = async () => {
    error.value = "";
    try {
      if (!unlisten) {
        const stop = await listen<ReceiverStatus>("cast-receiver-status", ({ payload }) => {
          if (disposed) return;
          revision++;
          applyStatus(payload);
        });
        if (disposed) {
          stop();
          return;
        }
        unlisten = stop;
      }
      const before = revision;
      const snapshot = await invoke<ReceiverStatus>("get_cast_receiver_status");
      if (!disposed && revision === before) applyStatus(snapshot);
    } catch {
      if (!disposed && !status.value) error.value = "Could not load the receiver setting.";
    }
  };

  const setEnabled = async (next: boolean) => {
    if (!status.value || saving.value || next === enabled.value) return;
    pending.value = next;
    error.value = "";
    const before = revision;
    try {
      const saved = await invoke<ReceiverStatus>("set_cast_receiver_enabled", { enabled: next });
      // The listener may already have advanced from starting to listening.
      if (!disposed && (revision === before || status.value?.enabled !== saved.enabled)) {
        applyStatus(saved);
      }
    } catch {
      if (!disposed) error.value = "Could not save the receiver setting. Try again.";
    } finally {
      pending.value = null;
    }
  };

  const editName = (value: string | null) => {
    if (saving.value) return;
    nameDraft.value = value === status.value?.deviceName ? null : value;
    error.value = "";
  };

  const saveName = async () => {
    if (!canRename.value) return;
    const name = deviceName.value.trim();
    const before = revision;
    renaming.value = true;
    error.value = "";
    try {
      const saved = await invoke<ReceiverStatus>("set_cast_receiver_name", { name });
      if (disposed) return;
      if (revision === before || status.value?.deviceName !== saved.deviceName) applyStatus(saved);
      nameDraft.value = null;
    } catch {
      if (!disposed) error.value = "Could not save the receiver name. Try again.";
    } finally {
      renaming.value = false;
    }
  };

  onMounted(load);
  onBeforeUnmount(() => {
    disposed = true;
    unlisten?.();
  });

  return { status, enabled, saving, online, hint, error, load, setEnabled,
    deviceName, nameInvalid, canRename, editName, saveName };
};
