<script setup lang="ts">
import { computed, ref } from "vue";
import type { PlaylistDownloadMenu } from "../composables/usePlaylistDownloads";
import { settingsLocale, translateSettingsText } from "../i18n";
import { formatPlaylistDownloadProgress } from "../utils/youtubeDownloadProgress";

const props = defineProps<{
    open: boolean;
    isFavorites?: boolean;
    canClear: boolean;
    download?: PlaylistDownloadMenu;
    placement?: { above: boolean; maxHeight: number };
}>();

const emit = defineEmits<{
    (e: "toggle"): void;
    (e: "close"): void;
    (e: "rename"): void;
    (e: "download"): void;
    (e: "download-settings"): void;
    (e: "clear"): void;
    (e: "delete"): void;
}>();

const trigger = ref<HTMLButtonElement | null>(null);
const tr = (text: string) => translateSettingsText(settingsLocale.value, text);

const downloadLabel = computed(() => {
    const download = props.download;
    switch (download?.state) {
        case "checking":
            return tr("Checking playlist…");
        case "retry":
            return tr("Retry checking playlist");
        case "downloaded":
            return tr("Playlist downloaded");
        case "downloading":
            return download.progress
                ? `${tr("Downloading playlist")} (${download.progress.completed}/${download.progress.total})`
                : tr("Downloading playlist");
        case "download":
            return tr("Download playlist");
    }
});

const currentDownloadLabel = computed(() => {
    const download = props.download;
    return download?.state === "downloading" && download.currentVideo
        ? formatPlaylistDownloadProgress(download.currentVideo, tr)
        : "";
});

const canDownload = computed(() =>
    props.download?.state === "download" || props.download?.state === "retry",
);

const onEscape = (event: KeyboardEvent) => {
    if (!props.open) return;
    event.stopPropagation();
    emit("close");
    trigger.value?.focus();
};

const onDownloadSettings = () => {
    trigger.value?.focus();
    emit("download-settings");
};

const onClear = () => {
    trigger.value?.focus();
    emit("clear");
};

const onDelete = () => {
    trigger.value?.focus();
    emit("delete");
};
</script>

<template>
    <div
        class="playlist-drawer__playlist-actions"
        @dblclick.stop
        @keydown.enter.stop
        @keydown.space.stop
        @keydown.esc="onEscape"
    >
        <button
            ref="trigger"
            class="playlist-drawer__playlist-more"
            type="button"
            draggable="false"
            :aria-label="tr('Playlist menu')"
            :title="tr('Playlist menu')"
            :aria-expanded="props.open"
            @pointerdown.stop
            @click.stop="emit('toggle')"
        >
            <svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
                <circle cx="12" cy="6" r="1.8" />
                <circle cx="12" cy="12" r="1.8" />
                <circle cx="12" cy="18" r="1.8" />
            </svg>
        </button>
        <div
            v-if="props.open"
            class="playlist-drawer__playlist-menu"
            :class="{
                'playlist-drawer__playlist-menu--above': props.placement?.above,
                'playlist-drawer__playlist-menu--downloadable': props.download,
            }"
            :style="{ maxHeight: props.placement && `${props.placement.maxHeight}px` }"
            @click.stop
        >
            <button
                v-if="!props.isFavorites"
                class="playlist-drawer__playlist-menu-item"
                type="button"
                @click="emit('rename')"
            >
                {{ tr("Edit Playlist Name") }}
            </button>
            <button
                v-if="!props.isFavorites && downloadLabel"
                class="playlist-drawer__playlist-menu-item playlist-drawer__playlist-menu-download"
                type="button"
                :aria-disabled="!canDownload"
                @click="canDownload && emit('download')"
            >
                <span aria-live="polite" :title="downloadLabel">{{ downloadLabel }}</span>
                <span
                    v-if="currentDownloadLabel"
                    class="playlist-drawer__playlist-menu-download-progress"
                    :title="currentDownloadLabel"
                >{{ currentDownloadLabel }}</span>
            </button>
            <button
                v-if="props.download"
                class="playlist-drawer__playlist-menu-item"
                type="button"
                :disabled="props.download.state === 'checking' || props.download.state === 'retry'"
                @click="onDownloadSettings"
            >
                {{ tr("Download settings") }}
            </button>
            <button
                class="playlist-drawer__playlist-menu-item playlist-drawer__playlist-menu-item--danger"
                type="button"
                :disabled="!props.canClear"
                @click="onClear"
            >
                {{ tr("Clear Playlist") }}
            </button>
            <button
                v-if="!props.isFavorites"
                class="playlist-drawer__playlist-menu-item playlist-drawer__playlist-menu-item--danger"
                type="button"
                @click="onDelete"
            >
                {{ tr("Delete Playlist") }}
            </button>
        </div>
    </div>
</template>

<style scoped>
.playlist-drawer__playlist-actions {
    position: relative;
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 3;
}

.playlist-drawer__playlist-more {
    width: 28px;
    height: 28px;
    border: none;
    background: transparent;
    border-radius: 8px;
    color: inherit;
    cursor: pointer;
    display: grid;
    place-items: center;
}

.playlist-drawer__playlist-more:hover {
    background: rgba(0, 0, 0, 0.08);
}

.playlist-drawer__playlist-more:focus-visible {
    outline: 2px solid rgba(57, 108, 216, 0.6);
    outline-offset: 1px;
}

.playlist-drawer__playlist-more svg {
    width: 18px;
    height: 18px;
}

.playlist-drawer__playlist-menu {
    position: absolute;
    top: calc(100% + 6px);
    right: 0;
    min-width: 170px;
    box-sizing: border-box;
    overflow-y: auto;
    border-radius: 10px;
    border: 1px solid rgba(0, 0, 0, 0.12);
    background: rgba(255, 255, 255, 0.98);
    box-shadow: 0 10px 24px rgba(0, 0, 0, 0.18);
    padding: 4px;
    z-index: 8;
}

.playlist-drawer__playlist-menu--above {
    top: auto;
    bottom: calc(100% + 6px);
}

.playlist-drawer__playlist-menu--downloadable {
    width: min(216px, calc(86vw - 48px));
}

.playlist-drawer__playlist-menu-item {
    width: 100%;
    border: none;
    background: transparent;
    color: inherit;
    border-radius: 7px;
    text-align: left;
    font-size: 12px;
    font-weight: 600;
    padding: 8px 10px;
    cursor: pointer;
}

.playlist-drawer__playlist-menu-item:not(:disabled, [aria-disabled="true"]):hover {
    background: rgba(0, 0, 0, 0.08);
}

.playlist-drawer__playlist-menu-item:is(:disabled, [aria-disabled="true"]) {
    opacity: 0.7;
    cursor: default;
}

/* Keep Clear and Delete in place throughout the download, including completion. */
.playlist-drawer__playlist-menu-download {
    display: flex;
    flex-direction: column;
    justify-content: center;
    gap: 2px;
    height: 40px;
    padding-block: 0;
    font-variant-numeric: tabular-nums;
}

.playlist-drawer__playlist-menu-download > span {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
}

.playlist-drawer__playlist-menu-download-progress {
    font-size: 11px;
    font-weight: 400;
}

.playlist-drawer__playlist-menu-item--danger {
    color: rgba(168, 35, 35, 0.95);
}

@media (prefers-color-scheme: dark) {
    :root:not([data-theme]) .playlist-drawer__playlist-menu {
        border-color: rgba(255, 255, 255, 0.2);
        background: rgba(26, 26, 26, 0.96);
    }

    :root:not([data-theme]) .playlist-drawer__playlist-more:hover,
    :root:not([data-theme]) .playlist-drawer__playlist-menu-item:not(:disabled, [aria-disabled="true"]):hover {
        background: rgba(255, 255, 255, 0.1);
    }
}

:root:is([data-theme="dark"], [data-theme="graphite"]) .playlist-drawer__playlist-menu {
    border-color: rgba(255, 255, 255, 0.2);
    background: rgba(26, 26, 26, 0.96);
}

:root:is([data-theme="dark"], [data-theme="graphite"]) .playlist-drawer__playlist-more:hover,
:root:is([data-theme="dark"], [data-theme="graphite"]) .playlist-drawer__playlist-menu-item:not(:disabled, [aria-disabled="true"]):hover {
    background: rgba(255, 255, 255, 0.1);
}
</style>
