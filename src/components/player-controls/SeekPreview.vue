<script setup lang="ts">
import { ref, watchPostEffect } from "vue";
import { useSeekPreview } from "../../composables/useSeekPreview";
import type { SeekPreviewSource } from "../../types/events";

const props = defineProps<{ source: SeekPreviewSource; ratio: number | null; duration: number }>();
const canvas = ref<HTMLCanvasElement>();
const tile = useSeekPreview(props.source, () => props.ratio, () => props.duration);
const aspect = props.source.width / props.source.height;

watchPostEffect(() => {
  const context = canvas.value?.getContext("2d");
  if (!context || !tile.value) return;
  const { image, x, y, width, height } = tile.value;
  context.drawImage(image, x, y, width, height, 0, 0, width, height);
});
</script>

<template>
  <canvas
    v-if="tile && ratio !== null"
    ref="canvas"
    class="seek-preview"
    aria-hidden="true"
    :width="tile.width"
    :height="tile.height"
    :style="{
      '--position': ratio * 100 + '%',
      '--aspect': aspect,
    }"
  />
</template>

<style scoped>
.seek-preview {
  --preview-width: min(224px, 100%, 32vh * var(--aspect));
  position: absolute;
  left: clamp(calc(var(--preview-width) / 2), var(--position), calc(100% - var(--preview-width) / 2));
  bottom: 40px;
  transform: translateX(-50%);
  width: var(--preview-width);
  aspect-ratio: var(--aspect);
  height: auto;
  border-radius: 7px;
  box-shadow:
    0 0 0 1px rgb(255 255 255 / 24%),
    0 3px 14px rgb(0 0 0 / 45%);
  pointer-events: none;
  z-index: 5;
}
</style>
