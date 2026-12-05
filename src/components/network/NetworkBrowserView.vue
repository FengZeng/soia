<script setup lang="ts">
import { computed, ref, watch } from "vue";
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

const listEl = ref<HTMLElement | null>(null);
const tr = (text: string): string =>
    translateSettingsText(settingsLocale.value, text);

const scrollEntryPath = computed(() => {
    if (props.isLoading) return null;
    if (props.returnTargetPath !== null) return props.returnTargetPath;
    return props.entries.find(
        (entry) => entry.isActive || entry.containsActive,
    )?.path ?? null;
});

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
        scrollEntryPath,
        () => props.isLoading,
    ],
    (
        [list, isVisible, path, returnTarget, url, entryPath, isLoading],
        [previousList, wasVisible, previousPath, previousReturnTarget, previousUrl],
    ) => {
        if (!list || !isVisible) {
            refreshScrollTop = null;
            return;
        }

        const isEnteringDirectory = list !== previousList || !wasVisible || path !== previousPath;
        if (isEnteringDirectory) refreshScrollTop = null;
        if (refreshScrollTop !== null) {
            if (isLoading) return;
            list.scrollTop = refreshScrollTop;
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
        if (!pendingScroll || entryPath === null) return;

        const entry = list.querySelector<HTMLElement>(
            returnTarget !== null
                ? ".network-entry--return-target"
                : ".network-entry--active, .network-entry--contains-active",
        );
        if (!entry) return;

        pendingScroll = false;
        const top = entry.offsetTop - (list.clientHeight - entry.clientHeight) / 2;
        list.scrollTo({ top: Math.max(0, top), behavior: "auto" });
    },
    { flush: "post" },
);
</script>

<template>
    <div ref="listEl" class="network-browser-list">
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
            <template v-else>
                <button
                    v-for="file in props.entries"
                    :key="file.path"
                    class="network-entry"
                    :class="{
                        'network-entry--dir': file.type === 'DIR',
                        'network-entry--parent': file.isParent,
                        'network-entry--active': file.isActive,
                        'network-entry--contains-active':
                            file.containsActive,
                        'network-entry--return-target': file.path === props.returnTargetPath,
                    }"
                    type="button"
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
                <div v-if="!props.hasFiles" class="panel__empty">
                    <div class="panel__empty-title">{{ tr("Empty folder") }}</div>
                    <div class="panel__empty-body">
                        {{ tr("No files found for this location.") }}
                    </div>
                </div>
            </template>
        </div>
    </div>
</template>
