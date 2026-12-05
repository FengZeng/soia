<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref, watch } from "vue";
import { useVirtualDirectoryRows } from "../composables/useVirtualDirectoryRows";
import type { NetworkBrowseResultDto } from "../core-client/generated/NetworkBrowseResultDto";
import type { NetworkConnectionSummaryDto } from "../core-client/generated/NetworkConnectionSummaryDto";
import type { PlaybackSnapshotDto } from "../core-client/generated/PlaybackSnapshotDto";
import type { SaveNetworkConnectionDto } from "../core-client/generated/SaveNetworkConnectionDto";
import { filterNetworkFilesForDisplay } from "../utils/networkEntries";
import { remoteCoreClient } from "./remoteCoreClient";
import RemoteNetworkConnectionModal from "./RemoteNetworkConnectionModal.vue";

const props = defineProps<{ active: boolean }>();

const connections = ref<NetworkConnectionSummaryDto[]>([]);
const selectedConnection = ref<NetworkConnectionSummaryDto | null>(null);
const result = ref<NetworkBrowseResultDto | null>(null);
const loading = ref(false);
const error = ref("");
const addConnectionOpen = ref(false);
const savingConnection = ref(false);
const saveConnectionError = ref("");
const pathHistory = ref<string[]>([]);
const returnTargetPath = ref<string | null>(null);
const playbackKey = ref<string | null>(null);
const dlnaParentById = reactive(new Map<string, string>());
let unsubscribePlayback: (() => void) | null = null;
let browseRequest = 0;
let revealReturnTarget = false;
const atHome = computed(() => selectedConnection.value === null);
const isDlnaConnection = computed(() => {
  const protocol = selectedConnection.value?.protocol.trim().toLowerCase();
  return protocol === "http-dlna" || protocol === "dlna";
});
const rootPath = computed(() => isDlnaConnection.value ? "0" : "/");
const isAtConnectionRoot = computed(() => result.value?.path === rootPath.value);

const entryHeight = 50;
const entryGap = 10;
const toolbarEl = ref<HTMLElement | null>(null);
const rowsEl = ref<HTMLElement | null>(null);
const viewportTop = ref(0);
const viewportHeight = ref(0);
const { renderedRows, rowsHeight, entryStride, focusedRowKey, onListFocusOut, onEntryTab } = useVirtualDirectoryRows({
  entries: () => result.value?.entries ?? [],
  rowsEl,
  viewportTop,
  viewportHeight,
  entryHeight,
  entryGap,
});

const getViewportBounds = () => {
  const viewport = window.visualViewport;
  const top = viewport?.offsetTop ?? 0;
  const bottom = top + (viewport?.height ?? window.innerHeight);
  return { top, bottom };
};

const measureViewport = () => {
  const rows = rowsEl.value;
  if (!props.active || !rows) return;
  const { top, bottom } = getViewportBounds();
  const toolbarBottom = toolbarEl.value?.getBoundingClientRect().bottom ?? top;
  const visibleTop = Math.min(bottom, Math.max(top, toolbarBottom));
  viewportTop.value = visibleTop - rows.getBoundingClientRect().top;
  viewportHeight.value = bottom - visibleTop;
};

const scrollToEntry = (index: number) => {
  const rows = rowsEl.value;
  if (!props.active || !rows) return;
  const { top, bottom } = getViewportBounds();
  const toolbar = toolbarEl.value;
  // Center against the space below the toolbar once it sticks.
  const stickyTop = toolbar ? Number.parseFloat(getComputedStyle(toolbar).top) || 0 : 0;
  const toolbarBottom = stickyTop + (toolbar?.offsetHeight ?? 0);
  const visibleTop = Math.min(bottom, Math.max(top, toolbarBottom));
  const rowCenter = rows.getBoundingClientRect().top + index * entryStride + entryHeight / 2;
  window.scrollBy({ top: rowCenter - (visibleTop + bottom) / 2, behavior: "auto" });
  measureViewport();
};

const onEntryFocus = (event: FocusEvent, rowKey: string) => {
  focusedRowKey.value = rowKey;
  const row = event.currentTarget;
  const toolbar = toolbarEl.value;
  if (
    !props.active || !toolbar ||
    !(row instanceof HTMLButtonElement) || !row.matches(":focus-visible")
  ) return;

  const { top, bottom } = getViewportBounds();
  const toolbarBottom = toolbar.getBoundingClientRect().bottom;
  const rowTop = row.getBoundingClientRect().top;
  if (toolbarBottom <= top || toolbarBottom >= bottom || rowTop >= toolbarBottom) return;

  window.scrollBy({ top: rowTop - toolbarBottom - entryGap / 2, behavior: "auto" });
  measureViewport();
};

watch(
  [rowsEl, () => props.active, () => result.value?.path, error, loading, returnTargetPath],
  ([rows, active, path], [previousRows, , previousPath]) => {
    if (!active || rows !== previousRows || path !== previousPath) focusedRowKey.value = null;
    measureViewport();
    if (!active || !rows || loading.value || !revealReturnTarget) return;

    revealReturnTarget = false;
    const index = result.value?.entries.findIndex((entry) => entry.path === returnTargetPath.value) ?? -1;
    if (index >= 0) scrollToEntry(index);
  },
  { flush: "post" },
);

const normalizeFilePath = (path: string) => {
  const trimmed = path.trim();
  if (!trimmed || trimmed === "/") return "/";
  return `${trimmed.startsWith("/") ? "" : "/"}${trimmed}`.replace(/\/+$/, "");
};
const normalizeDlnaObjectId = (path: string) => path.trim().replace(/^\/+/, "") || "0";
const parentPath = (path: string) => {
  const normalized = normalizeFilePath(path);
  if (normalized === "/") return null;
  const index = normalized.lastIndexOf("/");
  return index === 0 ? "/" : normalized.slice(0, index);
};
const connectionIdFromKey = (prefix: "webdav" | "smb", value: string) =>
  /^\d+$/.test(value) ? `${prefix}-${value}` : value;
type ActiveNetworkSource =
  | { kind: "webdav" | "smb"; connectionId: string; filePath: string }
  | { kind: "dlna"; connectionId: string; parentPath: string | null };
const activeNetworkSource = computed<ActiveNetworkSource | null>(() => {
  const key = playbackKey.value?.trim() ?? "";
  const parseFileKey = (prefix: string, kind: "webdav" | "smb") => {
    if (!key.startsWith(prefix)) return null;
    const value = key.slice(prefix.length);
    const slashIndex = value.indexOf("/");
    if (slashIndex <= 0) return null;
    try {
      const connectionId = connectionIdFromKey(kind, decodeURIComponent(value.slice(0, slashIndex)));
      return { kind, connectionId, filePath: normalizeFilePath(value.slice(slashIndex)) };
    } catch { return null; }
  };
  const fileSource = parseFileKey("soia-webdav://", "webdav")
    ?? parseFileKey("soia-smb://", "smb");
  if (fileSource) return fileSource;
  if (!key.startsWith("soia-dlna://")) return null;
  const value = key.slice("soia-dlna://".length);
  const slashIndex = value.indexOf("/");
  if (slashIndex <= 0) return null;
  const parts = value.slice(slashIndex + 1).split("/");
  try {
    return {
      kind: "dlna",
      connectionId: decodeURIComponent(value.slice(0, slashIndex)),
      parentPath: parts[1] ? normalizeDlnaObjectId(decodeURIComponent(parts[1])) : null,
    };
  } catch { return null; }
});
const activeFolderPaths = computed(() => {
  const source = activeNetworkSource.value;
  if (!source || source.connectionId !== selectedConnection.value?.id) return new Set<string>();
  const paths = new Set<string>();
  if (source.kind === "dlna") {
    let cursor = source.parentPath;
    while (cursor) {
      paths.add(cursor);
      cursor = dlnaParentById.get(cursor) ?? null;
    }
    return paths;
  }
  let cursor = parentPath(source.filePath);
  while (cursor) {
    paths.add(cursor);
    cursor = parentPath(cursor);
  }
  return paths;
});
const pathCrumbs = computed(() =>
  isAtConnectionRoot.value
    ? []
    : (result.value?.path ?? "")
        .split("/")
        .filter(Boolean)
        .map((label, index, segments) => ({
          label,
          path: `/${segments.slice(0, index + 1).join("/")}`,
        })),
);

const clearReturnTarget = () => {
  returnTargetPath.value = null;
  revealReturnTarget = false;
};

const load = async (path?: string, departedPath?: string): Promise<boolean> => {
  const connection = selectedConnection.value;
  if (!connection) return false;
  const previousPath = result.value?.path;
  const request = ++browseRequest;
  const isCurrentBrowse = () => request === browseRequest && selectedConnection.value === connection;
  loading.value = true;
  error.value = "";
  try {
    const nextResult = await remoteCoreClient.browseNetworkConnection({ connectionId: connection.id, path: path ?? null });
    if (!isCurrentBrowse()) return false;
    const isDlna = isDlnaConnection.value;
    const entries = filterNetworkFilesForDisplay(nextResult.entries, isDlna);

    if (nextResult.path !== previousPath) {
      clearReturnTarget();
      if (departedPath !== undefined) {
        const target = isDlna ? departedPath : normalizeFilePath(departedPath);
        const entry = entries.find((item) =>
          item.entryType === "dir" && (isDlna ? item.path : normalizeFilePath(item.path)) === target,
        );
        if (entry) {
          returnTargetPath.value = entry.path;
          revealReturnTarget = true;
        }
      }
    }
    result.value = { ...nextResult, entries };
    if (isDlna) {
      const currentPath = normalizeDlnaObjectId(nextResult.path);
      for (const entry of entries) {
        dlnaParentById.set(normalizeDlnaObjectId(entry.path), currentPath);
      }
    }
    return true;
  } catch {
    if (isCurrentBrowse()) error.value = "Network browse failed";
    return false;
  } finally {
    if (request === browseRequest) loading.value = false;
  }
};
// An empty path is an initial connection request. The host resolves it to the
// connection's shared defaultPath, which the desktop app updates after browsing.
const openConnection = (connection: NetworkConnectionSummaryDto) => {
  selectedConnection.value = connection;
  result.value = null;
  pathHistory.value = [];
  clearReturnTarget();
  dlnaParentById.clear();
  void load();
};
const goHome = () => {
  browseRequest += 1;
  selectedConnection.value = null;
  result.value = null;
  pathHistory.value = [];
  clearReturnTarget();
  error.value = "";
  loading.value = false;
};
const refresh = async () => {
  if (loading.value) return;
  if (!selectedConnection.value) {
    loading.value = true; error.value = "";
    try { connections.value = await remoteCoreClient.getNetworkConnections(); }
    catch { error.value = "Network connections are unavailable"; }
    finally { loading.value = false; }
    return;
  }
  await load(result.value?.path);
};
const errorMessage = (value: unknown) => {
  if (!value || typeof value !== "object") return "Failed to add connection";
  const clientError = value as { type?: string; message?: string; error?: { message?: string } };
  return clientError.error?.message || clientError.message || "Failed to add connection";
};
const openAddConnection = () => {
  saveConnectionError.value = "";
  addConnectionOpen.value = true;
};
const closeAddConnection = () => {
  if (savingConnection.value) return;
  addConnectionOpen.value = false;
  saveConnectionError.value = "";
};
const saveConnection = async (connection: SaveNetworkConnectionDto) => {
  savingConnection.value = true;
  saveConnectionError.value = "";
  try {
    connections.value = await remoteCoreClient.saveNetworkConnection(connection);
    addConnectionOpen.value = false;
  } catch (nextError) {
    saveConnectionError.value = errorMessage(nextError);
  } finally {
    savingConnection.value = false;
  }
};
const goBack = async () => {
  if (loading.value) return;
  const currentPath = result.value?.path;
  if (!currentPath || isAtConnectionRoot.value) {
    goHome();
    return;
  }
  const previousPath = pathHistory.value.at(-1);
  const fallbackParentPath = isDlnaConnection.value ? null : parentPath(currentPath);
  if (await load(previousPath ?? fallbackParentPath ?? rootPath.value, currentPath) && previousPath !== undefined) {
    pathHistory.value.pop();
  }
};
const browsePath = async (path: string) => {
  const currentPath = result.value?.path;
  if (loading.value || path === currentPath) return;
  const index = pathHistory.value.lastIndexOf(path);
  let departedPath = index >= 0 ? pathHistory.value[index + 1] ?? currentPath : undefined;
  if (departedPath === undefined && isDlnaConnection.value && path === rootPath.value) {
    departedPath = pathHistory.value[0] ?? currentPath;
  }
  if (departedPath === undefined && currentPath !== undefined && !isDlnaConnection.value) {
    const ancestor = normalizeFilePath(path);
    const prefix = ancestor === "/" ? "/" : `${ancestor}/`;
    const current = normalizeFilePath(currentPath);
    if (current.startsWith(prefix)) {
      const child = current.slice(prefix.length).split("/")[0];
      if (child) departedPath = prefix + child;
    }
  }
  if (await load(path, departedPath)) {
    pathHistory.value = index >= 0 ? pathHistory.value.slice(0, index) : [];
  }
};
const open = async (entry: NetworkBrowseResultDto["entries"][number]) => {
  if (entry.entryType === "dir") {
    const currentPath = result.value?.path;
    if (currentPath && await load(entry.path)) pathHistory.value.push(currentPath);
    return;
  }
  if (entry.playbackKey) {
    clearReturnTarget();
    void remoteCoreClient.execute({ type: "playSource", key: entry.playbackKey, title: entry.name });
  }
};

const isPlayingEntry = (entry: NetworkBrowseResultDto["entries"][number]) =>
  entry.entryType !== "dir" && entry.playbackKey === playbackKey.value;
const containsPlayingEntry = (entry: NetworkBrowseResultDto["entries"][number]) =>
  entry.entryType === "dir"
    && activeFolderPaths.value.has(
      isDlnaConnection.value
        ? normalizeDlnaObjectId(entry.path)
        : normalizeFilePath(entry.path),
    );

onMounted(() => {
  window.addEventListener("scroll", measureViewport, { passive: true });
  window.addEventListener("resize", measureViewport);
  window.visualViewport?.addEventListener("scroll", measureViewport, { passive: true });
  window.visualViewport?.addEventListener("resize", measureViewport);
  unsubscribePlayback = remoteCoreClient.subscribe((snapshot: PlaybackSnapshotDto) => {
    playbackKey.value = snapshot.playbackKey;
  });
  void refresh();
});

onBeforeUnmount(() => {
  window.removeEventListener("scroll", measureViewport);
  window.removeEventListener("resize", measureViewport);
  window.visualViewport?.removeEventListener("scroll", measureViewport);
  window.visualViewport?.removeEventListener("resize", measureViewport);
  unsubscribePlayback?.();
  unsubscribePlayback = null;
});
</script>
<template>
  <section class="remote-network">
    <div
      ref="toolbarEl"
      class="remote-network__toolbar"
      :class="{ 'remote-network__toolbar--browser': !atHome }"
    >
      <div class="remote-network__heading">
        <button
          v-if="!atHome"
          class="remote-network__home"
          aria-label="Network home"
          title="Home"
          @click="goHome"
        >
          <svg viewBox="0 0 24 24" aria-hidden="true">
            <path d="M4 10.5 12 4l8 6.5v8A1.5 1.5 0 0 1 18.5 20h-13A1.5 1.5 0 0 1 4 18.5Z"/>
            <path d="M9 20v-6h6v6"/>
          </svg>
        </button>
        <h2>{{ atHome ? 'Media sources' : selectedConnection?.label }}</h2>
        <button
          v-if="atHome"
          class="remote-network__add"
          aria-label="Add connection"
          title="Add connection"
          @click="openAddConnection"
        >+</button>
        <button
          class="remote-network__refresh"
          :disabled="loading"
          aria-label="Refresh"
          title="Refresh"
          @click="refresh"
        >
          <svg viewBox="0 0 24 24" aria-hidden="true">
            <path d="M17.65 6.35C16.2 4.9 14.21 4 12 4c-4.42 0-7.99 3.58-7.99 8s3.57 8 7.99 8c3.73 0 6.84-2.55 7.73-6h-2.08c-.82 2.33-3.04 4-5.65 4-3.31 0-6-2.69-6-6s2.69-6 6-6c1.66 0 3.14.69 4.22 1.78L13 11h7V4z"/>
          </svg>
        </button>
      </div>
      <p v-if="error" class="remote-playlists__error">{{ error }}</p>
      <div v-if="!atHome" class="remote-network__path">
        <button
          type="button"
          class="remote-network__back"
          :disabled="loading"
          :aria-label="!result || isAtConnectionRoot ? 'Back to Network Home' : 'Back to parent folder'"
          @click="goBack"
        >
          <svg viewBox="0 0 24 24" aria-hidden="true"><path d="m14 18-6-6 6-6M8 12h12"/></svg>
        </button>
        <button
          type="button"
          class="remote-network__crumb remote-network__crumb--root"
          :disabled="loading || isAtConnectionRoot"
          @click="browsePath(rootPath)"
        >/</button>
        <template v-for="(crumb, index) in pathCrumbs" :key="crumb.path">
          <span v-if="index > 0">/</span>
          <button
            type="button"
            class="remote-network__crumb"
            :class="{ 'remote-network__crumb--current': crumb.path === result?.path }"
            :disabled="loading || crumb.path === result?.path"
            @click="browsePath(crumb.path)"
          >{{ crumb.label }}</button>
        </template>
      </div>
    </div>
    <div v-if="atHome" class="remote-network__connections"><button v-for="item in connections" :key="item.id" class="remote-network__entry" @click="openConnection(item)"><span>⌁</span><span>{{ item.label }}<small>{{ item.protocol }}</small></span></button><p v-if="!connections.length && !loading">No network sources available</p></div>
    <template v-else>
      <div
        v-if="result?.entries.length"
        ref="rowsEl"
        class="remote-network__entries"
        :style="{ height: rowsHeight + 'px', '--remote-network-entry-height': entryHeight + 'px' }"
        @focusout="onListFocusOut"
      >
        <button
          v-for="{ file: entry, index, rowKey } in (props.active ? renderedRows : [])"
          :key="rowKey"
          class="remote-network__entry"
          :class="{
            'remote-network__entry--playing': isPlayingEntry(entry),
            'remote-network__entry--contains-playing': containsPlayingEntry(entry),
            'remote-network__entry--return-target': entry.path === returnTargetPath,
          }"
          type="button"
          :style="{ top: index * entryStride + 'px' }"
          :data-entry-index="index"
          :aria-current="isPlayingEntry(entry) || containsPlayingEntry(entry) ? 'true' : undefined"
          @focus="onEntryFocus($event, rowKey)"
          @keydown.tab="onEntryTab($event, index, scrollToEntry)"
          @click="open(entry)"
        >
          <svg v-if="entry.entryType === 'dir'" class="remote-network__folder" viewBox="0 0 24 24" aria-hidden="true">
            <path d="M3 6.5A2.5 2.5 0 0 1 5.5 4H10l2 2.5h6.5A2.5 2.5 0 0 1 21 9v8.5a2.5 2.5 0 0 1-2.5 2.5h-13A2.5 2.5 0 0 1 3 17.5Z"/>
          </svg>
          <span v-else aria-hidden="true">▶</span>
          <span class="remote-network__entry-name" :title="entry.name">{{ entry.name }}</span>
          <small v-if="isPlayingEntry(entry)">Playing</small>
        </button>
      </div>
    </template>
    <p v-if="loading">Loading…</p>
    <RemoteNetworkConnectionModal :open="addConnectionOpen" :saving="savingConnection" :error="saveConnectionError" @close="closeAddConnection" @submit="saveConnection" />
  </section>
</template>
