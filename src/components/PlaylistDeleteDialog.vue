<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { settingsLocale, translateSettingsText } from "../i18n";
import { formatByteSize } from "../utils/formatByteSize";
import ConfirmDialog from "./ConfirmDialog.vue";

const props = defineProps<{
  target: { name: string; entryCount: number; pending: boolean } | null;
  preview: { removable: number; shared: number; unavailable: number; bytes: number } | null;
  loading: boolean;
  saving: boolean;
  deleteFailed: boolean;
  previewFailed: boolean;
  failedCount: number;
}>();

const emit = defineEmits<{
  (e: "cancel"): void;
  (e: "confirm", removeDownloads: boolean): void;
  (e: "retry"): void;
}>();

const tr = (text: string) => translateSettingsText(settingsLocale.value, text);
const removeDownloads = ref(false);
const deleted = computed(() => props.failedCount > 0);
const canRemove = computed(() =>
  !props.loading && !props.previewFailed && (props.preview?.removable ?? 0) > 0,
);
const confirmText = computed(() => {
  if (deleted.value) return tr("Close");
  if (props.saving) return tr("Deleting...");
  if (canRemove.value && removeDownloads.value) return tr("Delete playlist and files");
  if (canRemove.value || props.loading || props.previewFailed) return tr("Delete playlist only");
  return tr("Delete");
});

watch(
  [() => props.target, () => props.preview, () => props.loading, () => props.previewFailed],
  () => { removeDownloads.value = false; },
);

const confirm = () => {
  if (!props.target || props.saving) return;
  if (deleted.value) emit("cancel");
  else emit("confirm", canRemove.value && removeDownloads.value);
};
</script>

<template>
  <ConfirmDialog
    :open="!!target"
    :title="deleted ? tr('Playlist deleted') : tr('Delete Playlist')"
    :message="target?.name ?? ''"
    :confirm-text="confirmText"
    :cancel-text="tr('Cancel')"
    :hide-cancel="deleted"
    :confirm-variant="deleted ? 'primary' : 'danger'"
    :confirm-loading="saving"
    :error-message="deleteFailed ? tr('Could not delete the playlist. Please confirm again.') : ''"
    @cancel="emit('cancel')"
    @confirm="confirm"
  >
    <div v-if="target" class="playlist-delete">
      <div class="playlist-delete__summary">
        <strong :title="target.name">{{ target.name }}</strong>
        <span class="playlist-delete__hint">
          {{ tr(`${target.entryCount} ${target.entryCount === 1 ? 'item' : 'items'}`) }}
        </span>
      </div>
      <div v-if="deleted" role="alert">
        {{ tr(`${failedCount} ${failedCount === 1 ? 'file' : 'files'} could not be moved to Trash.`) }}
      </div>
      <template v-else>
        <div>
          {{ tr("Deleting this playlist cannot be undone.") }}
          <span v-if="target.pending">{{ tr("Unfinished downloads will be canceled.") }}</span>
        </div>
        <div v-if="loading" class="playlist-delete__hint" role="status">
          {{ tr("Checking downloads…") }}
        </div>
        <div v-else-if="previewFailed" role="alert">
          {{ tr("Could not check downloads. Your files will be kept.") }}
          <button type="button" class="playlist-delete__retry" :disabled="saving" @click="emit('retry')">
            {{ tr("Retry") }}
          </button>
        </div>
        <template v-else-if="preview">
          <label
            v-if="canRemove"
            class="playlist-delete__option"
            :class="{ 'is-checked': removeDownloads, 'is-disabled': saving }"
          >
            <input v-model="removeDownloads" type="checkbox" :disabled="saving" />
            <span>
              {{ tr(`Also move ${preview.removable} downloaded ${preview.removable === 1 ? 'file' : 'files'} to Trash`) }}
              <span class="playlist-delete__hint">({{ formatByteSize(preview.bytes) }})</span>
            </span>
          </label>
          <div v-if="preview.shared || preview.unavailable" class="playlist-delete__hint">
            <div v-if="preview.shared">{{ tr("Files kept for other playlists") }} ({{ preview.shared }})</div>
            <div v-if="preview.unavailable">{{ tr("Unavailable files skipped") }} ({{ preview.unavailable }})</div>
          </div>
        </template>
      </template>
    </div>
  </ConfirmDialog>
</template>

<style scoped>
.playlist-delete {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  gap: 10px;
}

.playlist-delete__summary,
.playlist-delete__option {
  --option-accent: var(--focus-color);
  display: flex;
  align-items: center;
  gap: 8px;
}

.playlist-delete__summary strong {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.playlist-delete__hint {
  font-size: 12px;
  opacity: 0.84;
}

span.playlist-delete__hint {
  white-space: nowrap;
}

.playlist-delete__option {
  gap: 11px;
  padding: 12px;
  border: 1px solid color-mix(in srgb, currentColor 24%, transparent);
  border-radius: 9px;
  background: color-mix(in srgb, currentColor 5%, transparent);
  font-weight: 500;
  cursor: pointer;
}

.playlist-delete__option.is-checked {
  --option-accent: #d44848;
  border-color: color-mix(in srgb, var(--option-accent) 80%, transparent);
  background: color-mix(in srgb, var(--option-accent) 13%, transparent);
}

.playlist-delete__option:not(.is-disabled):hover {
  border-color: var(--option-accent);
  background: color-mix(in srgb, var(--option-accent) 18%, transparent);
}

.playlist-delete__option.is-disabled {
  opacity: 0.65;
  cursor: default;
}

.playlist-delete__option input {
  -webkit-appearance: none;
  appearance: none;
  display: grid;
  place-items: center;
  flex: none;
  box-sizing: border-box;
  width: 20px;
  height: 20px;
  margin: 0;
  border: 2px solid var(--option-accent);
  border-radius: 5px;
  background: var(--ui-bg);
  cursor: inherit;
}

.playlist-delete__option input:checked {
  background: var(--option-accent);
}

.playlist-delete__option input:checked::after {
  content: "";
  width: 5px;
  height: 10px;
  border: solid white;
  border-width: 0 2px 2px 0;
  transform: translateY(-1px) rotate(45deg);
}

.playlist-delete__option input:focus-visible {
  outline: 2px solid var(--focus-color);
  outline-offset: 3px;
}

@media (forced-colors: active) {
  .playlist-delete__option input {
    appearance: auto;
  }
}

.playlist-delete__retry {
  border: 0;
  background: transparent;
  color: inherit;
  font: inherit;
  text-decoration: underline;
  cursor: pointer;
}
</style>
