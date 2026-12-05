<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import { useVirtualDirectoryRows } from "../../composables/useVirtualDirectoryRows";
import type { NetworkFileRow } from "../../types/network";
import { settingsLocale, translateSettingsText } from "../../i18n";

const props = defineProps<{
    isVisible: boolean;
    isLoading: boolean;
    isRefreshing: boolean;
    networkPath: string;
    returnTargetPath: string | null;
    currentUrl: string;
    entries: NetworkFileRow[];
    hasFiles: boolean;
}>();

const emit = defineEmits<{
    (e: "entry-click", entry: NetworkFileRow): void;
}>();

const entryHeight = 54;
const entryGap = 8;

const listEl = ref<HTMLElement | null>(null);
const rowsEl = ref<HTMLElement | null>(null);
const viewportHeight = ref(0);
const scrollTop = ref(0);
const tr = (text: string): string =>
    translateSettingsText(settingsLocale.value, text);

const { renderedRows, rowsHeight, entryStride, focusedRowKey, onListFocusOut, onEntryTab } = useVirtualDirectoryRows({
    entries: () => props.entries,
    rowsEl,
    viewportTop: scrollTop,
    viewportHeight,
    entryHeight,
    entryGap,
});

const syncScrollTop = () => {
    scrollTop.value = Math.max(0, listEl.value?.scrollTop ?? 0);
};

const measureViewport = () => {
    viewportHeight.value = listEl.value?.clientHeight ?? 0;
    syncScrollTop();
};

const scrollToOffset = (top: number) => {
    const list = listEl.value;
    if (!list) return;
    list.scrollTop = Math.max(0, top);
    syncScrollTop();
};

const scrollToEntry = (index: number) => {
    const rows = rowsEl.value;
    if (!rows) return;
    scrollToOffset(rows.offsetTop + index * entryStride - (viewportHeight.value - entryHeight) / 2);
};

let resizeObserver: ResizeObserver | undefined;
onMounted(() => {
    measureViewport();
    if (listEl.value && typeof ResizeObserver !== "undefined") {
        resizeObserver = new ResizeObserver(measureViewport);
        resizeObserver.observe(listEl.value);
    }
});
onUnmounted(() => resizeObserver?.disconnect());

const highlightedEntry = computed(() => {
    if (props.isLoading) return null;

    const returnTargetPath = props.returnTargetPath;
    if (returnTargetPath !== null) {
        const index = props.entries.findIndex(
            (entry) => entry.type === "DIR" && entry.path === returnTargetPath,
        );
        if (index >= 0) return { index, className: "network-entry--return-target" };
    }

    const playingIndex = props.entries.findIndex((entry) => entry.isActive);
    if (playingIndex >= 0) return { index: playingIndex, className: "network-entry--active" };

    const playingFolderIndex = props.entries.findIndex((entry) => entry.containsActive);
    return playingFolderIndex >= 0
        ? { index: playingFolderIndex, className: "network-entry--contains-active" }
        : null;
});
const scrollEntryIndex = computed(() => highlightedEntry.value?.index ?? -1);

let refreshScrollTop: number | null = null;
watch(
    () => props.isRefreshing,
    (isRefreshing) => {
        if (isRefreshing && props.isVisible) {
            // Capture the current offset before the loading state removes the rows.
            refreshScrollTop = listEl.value?.scrollTop ?? null;
        }
    },
);

let pendingScroll = false;
watch(
    [
        listEl,
        () => props.isVisible,
        () => props.networkPath,
        () => props.returnTargetPath,
        () => props.currentUrl,
        scrollEntryIndex,
        () => props.isLoading,
        () => props.entries.length,
    ],
    (
        [list, isVisible, path, returnTarget, url, entryIndex, isLoading],
        [previousList, wasVisible, previousPath, previousReturnTarget, previousUrl],
    ) => {
        if (!list || !isVisible) {
            refreshScrollTop = null;
            focusedRowKey.value = null;
            return;
        }

        measureViewport();
        const directoryChanged = list !== previousList || path !== previousPath;
        const isEnteringDirectory = directoryChanged || !wasVisible;
        if (isLoading || isEnteringDirectory) focusedRowKey.value = null;
        if (isEnteringDirectory) refreshScrollTop = null;
        if (directoryChanged) scrollToOffset(0);
        if (refreshScrollTop !== null) {
            if (isLoading) return;
            scrollToOffset(refreshScrollTop);
            refreshScrollTop = null;
            pendingScroll = false;
            return;
        }

        const hasNewReturnTarget = returnTarget !== null && returnTarget !== previousReturnTarget;
        if (isEnteringDirectory || hasNewReturnTarget) {
            pendingScroll = true;
        } else if (url !== previousUrl && returnTarget === null) {
            // Playback can change the URL while the file list is still visible.
            pendingScroll = false;
        }
        if (!pendingScroll || entryIndex < 0 || !rowsEl.value) return;

        pendingScroll = false;
        scrollToEntry(entryIndex);
    },
    { flush: "post" },
);
</script>

<template>
    <div
        ref="listEl"
        class="network-browser-list"
        @scroll.passive="syncScrollTop"
        @focusout="onListFocusOut"
    >
        <div class="network-browser-content">
            <div
                v-if="props.isLoading"
                class="network-folder-loading"
                aria-live="polite"
            >
                <div class="network-files-loader__spinner"></div>
                <div class="network-files-loader__text">
                    {{ tr("Loading") }} {{ props.networkPath }}
                </div>
            </div>
            <div
                v-else-if="props.entries.length"
                ref="rowsEl"
                class="network-browser-rows"
                :style="{ height: rowsHeight + 'px', '--network-entry-height': entryHeight + 'px' }"
            >
                <button
                    v-for="{ file, index, rowKey } in renderedRows"
                    :key="rowKey"
                    class="network-entry"
                    :class="[
                        {
                            'network-entry--dir': file.type === 'DIR',
                            'network-entry--parent': file.isParent,
                        },
                        highlightedEntry?.index === index ? highlightedEntry.className : undefined,
                    ]"
                    type="button"
                    :style="{ top: index * entryStride + 'px' }"
                    :data-entry-index="index"
                    @focus="focusedRowKey = rowKey"
                    @keydown.tab="onEntryTab($event, index, scrollToEntry)"
                    @click="emit('entry-click', file)"
                >
                    <div
                        class="network-entry__icon"
                        :class="{
                            'network-entry__icon--dir': file.type === 'DIR',
                            'network-entry__icon--parent': file.isParent,
                        }"
                    >
                        <svg
                            v-if="file.isParent"
                            viewBox="0 0 24 24"
                            fill="none"
                            stroke="currentColor"
                            stroke-width="2"
                            stroke-linecap="round"
                            stroke-linejoin="round"
                        >
                            <path d="M10 8l-4 4 4 4" />
                            <path d="M20 12H6" />
                        </svg>
                        <svg
                            v-else-if="file.type === 'DIR'"
                            viewBox="0 0 24 24"
                            fill="none"
                            stroke="currentColor"
                            stroke-width="2"
                            stroke-linecap="round"
                            stroke-linejoin="round"
                        >
                            <path
                                d="M3 7a2 2 0 0 1 2-2h5l2 2h7a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"
                            />
                        </svg>
                        <svg
                            v-else
                            viewBox="0 0 24 24"
                            fill="none"
                            stroke="currentColor"
                            stroke-width="2"
                            stroke-linecap="round"
                            stroke-linejoin="round"
                        >
                            <path
                                d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8z"
                            />
                            <path d="M14 3v5h5" />
                        </svg>
                    </div>
                    <div class="network-entry__content">
                        <div class="network-entry__name">
                            {{ file.name }}
                        </div>
                        <div class="network-entry__meta">
                            <span>{{
                                file.type === "DIR"
                                    ? file.isParent
                                        ? tr("Parent folder")
                                        : tr("Folder")
                                    : file.playbackProgressText || file.size
                            }}</span>
                            <span>{{ file.modified || "—" }}</span>
                        </div>
                    </div>
                    <svg
                        v-if="file.type === 'DIR'"
                        class="network-entry__chevron"
                        viewBox="0 0 24 24"
                        fill="none"
                        stroke="currentColor"
                        stroke-width="2"
                        stroke-linecap="round"
                        stroke-linejoin="round"
                    >
                        <path d="M9 6l6 6-6 6" />
                    </svg>
                </button>
            </div>
            <div v-else-if="!props.hasFiles" class="panel__empty">
                <div class="panel__empty-title">{{ tr("Empty folder") }}</div>
                <div class="panel__empty-body">
                    {{ tr("No files found for this location.") }}
                </div>
            </div>
        </div>
    </div>
</template>
