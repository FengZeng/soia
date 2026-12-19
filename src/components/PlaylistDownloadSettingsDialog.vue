<script setup lang="ts">
import { toRef } from "vue";
import { usePlaylistDownloadSettings } from "../composables/usePlaylistDownloadSettings";
import { settingsLocale, translateSettingsText } from "../i18n";
import { YTDL_MAX_RESOLUTION_OPTIONS, YTDL_VIDEO_CODEC_OPTIONS } from "../mock/settings";
import type { Playlist } from "../types/playlist";
import ConfirmDialog from "./ConfirmDialog.vue";

const props = defineProps<{ playlist: Pick<Playlist, "id" | "name"> | null }>();
const emit = defineEmits<{ (e: "close"): void }>();
const tr = (text: string) => translateSettingsText(settingsLocale.value, text);
const { draft, defaults, loading, saving, choosing, error, reload, chooseDirectory, save } =
    usePlaylistDownloadSettings(toRef(props, "playlist"), () => emit("close"));
</script>

<template>
    <ConfirmDialog
        :open="!!props.playlist"
        :title="tr('Download settings')"
        :message="props.playlist?.name ?? ''"
        :confirm-text="tr('Save')"
        :cancel-text="tr('Cancel')"
        :confirm-loading="saving"
        :confirm-disabled="!draft || choosing"
        :error-message="tr(error)"
        confirm-variant="primary"
        @cancel="emit('close')"
        @confirm="save"
    >
        <div class="download-settings">
            <div class="download-settings__playlist" :title="props.playlist?.name">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
                    <path d="M3 5h17M3 11h9M3 17h9" />
                    <path d="m16 11 6 4-6 4z" fill="currentColor" stroke="none" />
                </svg>
                <span>{{ props.playlist?.name }}</span>
            </div>
            <template v-if="draft && defaults">
                <div class="download-settings__field">
                    <div class="download-settings__label">
                        <span>{{ tr("Save to") }}</span>
                        <button
                            v-if="draft.directory"
                            type="button"
                            class="download-settings__link"
                            :disabled="saving || choosing"
                            @click="draft.directory = null"
                        >{{ tr("Use default folder") }}</button>
                        <span v-else class="download-settings__hint">{{ tr("Default folder") }}</span>
                    </div>
                    <button
                        type="button"
                        class="download-settings__control download-settings__folder"
                        :disabled="saving || choosing"
                        :aria-label="tr('Select playlist download folder')"
                        :title="draft.directory ?? defaults.directory"
                        @click="chooseDirectory"
                    >
                        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linejoin="round" aria-hidden="true">
                            <path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z" />
                        </svg>
                        <span>{{ draft.directory ?? defaults.directory }}</span>
                        <strong>{{ tr("Browse") }}</strong>
                    </button>
                </div>
                <div class="download-settings__format">
                    <label class="download-settings__field">
                        <span class="download-settings__label">{{ tr("Max resolution") }}</span>
                        <select v-model="draft.maxHeight" class="download-settings__control" :disabled="saving">
                            <option :value="null">{{ tr("Global") }} ({{ defaults.maxHeight }}p)</option>
                            <option v-for="resolution in YTDL_MAX_RESOLUTION_OPTIONS" :key="resolution" :value="parseInt(resolution, 10)">{{ resolution }}</option>
                        </select>
                    </label>
                    <label class="download-settings__field">
                        <span class="download-settings__label">{{ tr("Preferred Video Codec") }}</span>
                        <select v-model="draft.videoCodec" class="download-settings__control" :disabled="saving">
                            <option :value="null">{{ tr("Global") }} ({{ tr(defaults.videoCodec) }})</option>
                            <option v-for="codec in YTDL_VIDEO_CODEC_OPTIONS" :key="codec" :value="codec">{{ tr(codec) }}</option>
                        </select>
                    </label>
                </div>
                <p class="download-settings__hint">{{ tr("Applies to new YouTube downloads in this playlist.") }}</p>
            </template>
            <span v-else-if="loading" role="status">{{ tr("Loading") }}…</span>
            <button v-else class="download-settings__link" type="button" @click="reload">{{ tr("Retry") }}</button>
        </div>
    </ConfirmDialog>
</template>

<style scoped>
.download-settings {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 15px;
    --accent: #9ac2ff;
}

:global(:root[data-theme="light"] .download-settings) {
    --accent: #245dbd;
}

.download-settings__playlist,
.download-settings__folder,
.download-settings__label {
    display: flex;
    align-items: center;
    gap: 8px;
}

.download-settings svg {
    width: 16px;
    height: 16px;
    flex: none;
}

.download-settings__playlist span,
.download-settings__folder span {
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
}

.download-settings__format {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(156px, 100%), 1fr));
    gap: 12px;
}

.download-settings__field {
    display: grid;
    gap: 6px;
    min-width: 0;
    grid-template-columns: minmax(0, 1fr);
}

.download-settings__label {
    justify-content: space-between;
    font-weight: 600;
    font-size: 12px;
}

.download-settings__control {
    box-sizing: border-box;
    width: 100%;
    height: 38px;
    min-width: 0;
    padding: 0 10px;
    border-radius: 9px;
    border: 1px solid color-mix(in srgb, currentColor 18%, transparent);
    background-color: color-mix(in srgb, currentColor 6%, transparent);
    color: inherit;
    font: inherit;
    cursor: pointer;
}

.download-settings__control:hover {
    border-color: color-mix(in srgb, currentColor 35%, transparent);
}

.download-settings__control:focus-visible,
.download-settings__link:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
}

.download-settings__folder strong,
.download-settings__link {
    font-size: 12px;
    font-weight: 600;
    color: var(--accent);
}

.download-settings__folder strong {
    margin-left: auto;
    flex: none;
    white-space: nowrap;
}

.download-settings__link {
    padding: 0;
    border: none;
    background: none;
    cursor: pointer;
    justify-self: start;
}

.download-settings__link:hover {
    text-decoration: underline;
}

.download-settings__hint {
    margin: 0;
    opacity: 0.78;
    font-size: 12px;
    font-weight: 400;
}
</style>
