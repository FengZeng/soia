<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import { settingsLocale, translateSettingsText } from "../../i18n";

const props = defineProps<{
  crumbs: { label: string; path: string }[];
  currentPath: string;
  rootPath: string;
  isLoading: boolean;
}>();

const emit = defineEmits<{
  back: [];
  browse: [path: string];
}>();

const tr = (text: string) => translateSettingsText(settingsLocale.value, text);
const isAtRoot = computed(() => props.currentPath === props.rootPath);
const backLabel = computed(() =>
  tr(isAtRoot.value ? "Back to Network Home" : "Go to parent folder"),
);

const pathBarEl = ref<HTMLElement | null>(null);
const pathMeasureEl = ref<HTMLElement | null>(null);
const overflowEl = ref<HTMLElement | null>(null);
const overflowButtonEl = ref<HTMLButtonElement | null>(null);
const hiddenCrumbCount = ref(0);
const hiddenCrumbs = computed(() => props.crumbs.slice(0, hiddenCrumbCount.value));
const visibleCrumbs = computed(() => props.crumbs.slice(hiddenCrumbCount.value));
const isOverflowOpen = ref(false);
let resizeObserver: ResizeObserver | undefined;

const updateHiddenCrumbs = () => {
  const pathBar = pathBarEl.value;
  const measure = pathMeasureEl.value;
  if (!pathBar?.clientWidth || !measure) return;

  const style = getComputedStyle(pathBar);
  const gap = Number.parseFloat(style.columnGap) || 0;
  const availableWidth = pathBar.clientWidth
    - Number.parseFloat(style.paddingInlineStart)
    - Number.parseFloat(style.paddingInlineEnd);
  const [backWidth, rootWidth, overflowWidth, ...crumbWidths] = Array.from(
    measure.children,
    (element) => element.getBoundingClientRect().width,
  );
  const fixedWidth = backWidth + gap + rootWidth;
  const fullWidth = crumbWidths.reduce((width, crumb) => width + gap + crumb, fixedWidth);
  if (crumbWidths.length < 2 || fullWidth <= availableWidth) {
    hiddenCrumbCount.value = 0;
    isOverflowOpen.value = false;
    return;
  }

  // Reserve space for the current location, which can truncate within the bar.
  let firstVisible = crumbWidths.length - 1;
  let usedWidth = fixedWidth + gap + overflowWidth + gap + Math.min(crumbWidths[firstVisible], 112);
  while (firstVisible > 1) {
    const nextWidth = usedWidth + gap + crumbWidths[firstVisible - 1];
    if (nextWidth > availableWidth) break;
    usedWidth = nextWidth;
    firstVisible -= 1;
  }
  hiddenCrumbCount.value = firstVisible;
};

const browse = (path: string) => {
  isOverflowOpen.value = false;
  emit("browse", path);
};

const onEscape = (event: KeyboardEvent) => {
  if (!isOverflowOpen.value) return;
  event.stopPropagation();
  isOverflowOpen.value = false;
  overflowButtonEl.value?.focus();
};

const onDocumentPointerDown = (event: PointerEvent) => {
  if (isOverflowOpen.value && event.target instanceof Node && !overflowEl.value?.contains(event.target)) {
    isOverflowOpen.value = false;
  }
};

watch(
  [() => props.currentPath, () => props.crumbs],
  () => {
    isOverflowOpen.value = false;
    updateHiddenCrumbs();
  },
  { flush: "post" },
);

onMounted(() => {
  document.addEventListener("pointerdown", onDocumentPointerDown, true);
  if (typeof ResizeObserver !== "undefined" && pathBarEl.value && pathMeasureEl.value) {
    resizeObserver = new ResizeObserver(updateHiddenCrumbs);
    resizeObserver.observe(pathBarEl.value);
    resizeObserver.observe(pathMeasureEl.value);
  }
  updateHiddenCrumbs();
});

onUnmounted(() => {
  document.removeEventListener("pointerdown", onDocumentPointerDown, true);
  resizeObserver?.disconnect();
});
</script>

<template>
  <nav
    ref="pathBarEl"
    class="network-title__path"
    :aria-label="tr('Folder path')"
    :title="currentPath"
    @keydown.esc="onEscape"
  >
    <button
      class="network-title__back-btn"
      type="button"
      :disabled="isLoading"
      :aria-label="backLabel"
      :title="backLabel"
      @click="emit('back')"
    >
      <svg viewBox="0 -960 960 960" fill="currentColor" aria-hidden="true">
        <path d="m313-440 224 224-57 56-320-320 320-320 57 56-224 224h487v80H313Z" />
      </svg>
    </button>
    <button
      class="network-title__path-crumb network-title__path-root"
      :class="{ 'network-title__path-crumb--current': isAtRoot }"
      type="button"
      :aria-current="isAtRoot ? 'location' : undefined"
      :disabled="isLoading || isAtRoot"
      :aria-label="tr('Home')"
      :title="tr('Home')"
      @click="browse(rootPath)"
    >
      /
    </button>
    <div
      v-if="hiddenCrumbs.length"
      ref="overflowEl"
      class="network-title__path-segment network-title__path-overflow"
    >
      <button
        ref="overflowButtonEl"
        class="network-title__path-crumb network-title__path-ellipsis"
        type="button"
        :aria-label="tr('Show hidden path folders')"
        :aria-expanded="isOverflowOpen"
        :disabled="isLoading"
        @click="isOverflowOpen = !isOverflowOpen"
      >
        …
      </button>
      <div v-if="isOverflowOpen" class="network-title__path-menu">
        <button
          v-for="crumb in hiddenCrumbs"
          :key="crumb.path"
          class="network-title__path-menu-item"
          type="button"
          :title="crumb.label"
          :disabled="isLoading"
          @click="browse(crumb.path)"
        >
          {{ crumb.label }}
        </button>
      </div>
    </div>
    <div
      v-for="(crumb, index) in visibleCrumbs"
      :key="crumb.path"
      class="network-title__path-segment"
      :class="{ 'network-title__path-segment--current': crumb.path === currentPath }"
    >
      <span
        v-if="index > 0 || hiddenCrumbCount > 0"
        class="network-title__path-sep"
        aria-hidden="true"
      >/</span>
      <button
        class="network-title__path-crumb"
        :class="{ 'network-title__path-crumb--current': crumb.path === currentPath }"
        type="button"
        :title="crumb.label"
        :aria-current="crumb.path === currentPath ? 'location' : undefined"
        :disabled="isLoading || crumb.path === currentPath"
        @click="browse(crumb.path)"
      >
        {{ crumb.label }}
      </button>
    </div>
    <div
      ref="pathMeasureEl"
      class="network-title__path network-title__path-measure"
      aria-hidden="true"
    >
      <span class="network-title__back-btn"></span>
      <span
        class="network-title__path-crumb network-title__path-root"
        :class="{ 'network-title__path-crumb--current': isAtRoot }"
      >/</span>
      <div class="network-title__path-segment">
        <span class="network-title__path-crumb network-title__path-ellipsis">…</span>
      </div>
      <div v-for="(crumb, index) in crumbs" :key="crumb.path" class="network-title__path-segment">
        <span v-if="index > 0" class="network-title__path-sep">/</span>
        <span
          class="network-title__path-crumb"
          :class="{ 'network-title__path-crumb--current': crumb.path === currentPath }"
        >{{ crumb.label }}</span>
      </div>
    </div>
  </nav>
</template>
