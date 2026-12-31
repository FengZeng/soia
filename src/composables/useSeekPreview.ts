import { invoke } from "@tauri-apps/api/core";
import { computed, onScopeDispose, shallowRef, watch, type ComputedRef } from "vue";
import type { SeekPreviewGrid, SeekPreviewSource } from "../types/events";

const CACHE_BYTES = 32 * 1024 * 1024;
const MAX_MEDIUM_SHEETS = 5;
const DETAIL_DELAY_MS = 500;

type Tier = "detail" | "medium" | "overview";
type Sheet = { image: HTMLImageElement; width: number; height: number };

// YouTube may advertise 159px cells while serving 5 columns in an 800px
// image. The last sheet can also omit empty columns or rows entirely.
function cellSize(pixels: number, declared: number, full: number, used: number) {
  for (const cells of [used, full]) {
    const size = pixels / cells;
    if (Number.isInteger(size) && size > 0 && Math.abs(size - declared) <= 2) return size;
  }
  throw new Error("Invalid preview sheet dimensions");
}

async function loadSheet(generation: number, tier: Tier, index: number, grid: SeekPreviewGrid): Promise<Sheet> {
  const bytes = await invoke<ArrayBuffer>("get_seek_preview_sheet", { generation, tier, index });
  const type = new Uint8Array(bytes)[0] === 0xff ? "image/jpeg" : "image/webp";
  const url = URL.createObjectURL(new Blob([bytes], { type }));
  try {
    const image = new Image();
    image.src = url;
    await image.decode();
    const capacity = grid.columns * grid.rows;
    const count = Math.min(capacity, grid.frameCount - index * capacity);
    return {
      image,
      width: cellSize(image.naturalWidth, grid.width, grid.columns, Math.min(grid.columns, count)),
      height: cellSize(image.naturalHeight, grid.height, grid.rows, Math.ceil(count / grid.columns)),
    };
  } finally {
    URL.revokeObjectURL(url);
  }
}

function frameAt(ratio: number, grid: SeekPreviewGrid) {
  // Compensate for round-off at exact tile boundaries, e.g. (8 / 103) * 103.
  const index = Math.floor((ratio + Number.EPSILON) * grid.frameCount);
  return Math.max(0, Math.min(grid.frameCount - 1, index));
}

// Bilibili supplies each thumbnail's start time in seconds. Intervals vary.
function frameAtTime(seconds: number, timestamps: number[]) {
  let start = 0;
  let end = timestamps.length;
  while (start < end) {
    const mid = Math.floor((start + end) / 2);
    if (timestamps[mid] <= seconds) start = mid + 1;
    else end = mid;
  }
  return Math.max(0, start - 1);
}

function crop(sheet: Sheet, grid: SeekPreviewGrid, frame: number) {
  return {
    ...sheet,
    x: (frame % grid.columns) * sheet.width,
    y: (Math.floor(frame / grid.columns) % grid.rows) * sheet.height,
  };
}

function sheetBytes(grid: SeekPreviewGrid) {
  return grid.width * grid.height * grid.columns * grid.rows * 4;
}

type SheetPolicy =
  | { tier: "detail"; dwellRatio: () => number | null }
  | { tier: "detail"; preload: number; retryRatio: () => number | null }
  | { tier: "medium"; preload: number; onFailure: () => void };

function useSheets(
  generation: number,
  grid: SeekPreviewGrid,
  frame: ComputedRef<number | null>,
  maxSheets: number,
  policy: SheetPolicy,
) {
  const capacity = grid.columns * grid.rows;
  const sheet = computed(() => frame.value === null ? null : Math.floor(frame.value / capacity));
  const current = shallowRef<Sheet>();
  const cache = new Map<number, Sheet>();
  const retryAfter = new Map<number, number>();
  const loading = new Set<number>();
  const preload = "preload" in policy ? policy.preload : 0;
  const dwellRatio = "dwellRatio" in policy ? policy.dwellRatio : undefined;
  const retryRatio = "retryRatio" in policy ? policy.retryRatio : undefined;
  let nextPreload = 0;
  let wanted: number | null = null;
  let disposed = false;

  function coolingDown(index: number) {
    const until = retryAfter.get(index);
    return until !== undefined && Date.now() < until;
  }

  // Keep only the latest hover request ahead of the background work.
  function pump() {
    while (!disposed && loading.size < (preload > 1 ? 2 : 1)) {
      if (wanted === null && nextPreload >= preload) return;
      const index = wanted ?? nextPreload++;
      wanted = null;
      if (cache.has(index) || loading.has(index) || coolingDown(index)) continue;
      retryAfter.delete(index);
      loading.add(index);
      void fetchSheet(index);
    }
  }

  async function fetchSheet(index: number) {
    try {
      const image = await loadSheet(generation, policy.tier, index, grid);
      if (disposed) return;
      cache.set(index, image);
      while (cache.size > maxSheets) cache.delete(cache.keys().next().value!);
      if (sheet.value === index) current.value = image;
    } catch {
      // A missing preview never changes playback or raises a playback error.
      retryAfter.set(index, Date.now() + 15_000);
      if (!disposed && policy.tier === "medium") policy.onFailure();
    } finally {
      loading.delete(index);
      pump();
    }
  }

  // A Bilibili sheet can span the entire video. Movement within one tile
  // must also recheck a failed request, while duration changes can switch sheets.
  const trigger = retryRatio ? [sheet, retryRatio] : dwellRatio ?? sheet;
  watch(trigger, (_, __, onCleanup) => {
    wanted = null;
    const index = sheet.value;
    const cached = index === null ? undefined : cache.get(index);
    if (retryRatio && cached && cached === current.value) return;
    current.value = cached;
    if (index === null) return;
    if (cached) {
      cache.delete(index);
      cache.set(index, cached);
      return;
    }
    const request = () => {
      wanted = index;
      pump();
    };
    if (!dwellRatio) {
      // Don't queue a retry during cooldown behind another sheet's download.
      if (retryRatio && (loading.has(index) || coolingDown(index))) return;
      request();
    } else {
      const timer = window.setTimeout(request, DETAIL_DELAY_MS);
      onCleanup(() => window.clearTimeout(timer));
    }
  }, { immediate: true });
  pump();

  onScopeDispose(() => {
    disposed = true;
    cache.clear();
    current.value = undefined;
  });

  return computed(() => current.value && frame.value !== null ? crop(current.value, grid, frame.value) : null);
}

// Keyed by playback generation. Keep decoded sheets across mouse leaves,
// but never reuse one after a reload, even when the video URL is unchanged.
export function useSeekPreview(source: SeekPreviewSource, ratio: () => number | null, duration: () => number) {
  const { generation, medium, overview, timestamps } = source;
  const frame = computed(() => {
    const value = ratio();
    if (value === null || !Number.isFinite(value)) return null;
    if (!timestamps) return frameAt(value, source);
    const length = duration();
    if (!Number.isFinite(length) || length <= 0) return null;
    return frameAtTime((value + Number.EPSILON) * length, timestamps);
  });

  // Reserve at most half the decoded cache for medium sheets. Unusually large
  // grids, like long videos, can use the overview and load medium on demand.
  const count = medium ? Math.ceil(medium.frameCount / (medium.columns * medium.rows)) : 0;
  const mediumLimit = medium
    ? Math.min(count, MAX_MEDIUM_SHEETS, Math.max(1, Math.floor(CACHE_BYTES / 2 / sheetBytes(medium))))
    : 0;
  const preload = count <= mediumLimit ? count : 0;
  const remaining = CACHE_BYTES - (medium ? mediumLimit * sheetBytes(medium) : 0) - (overview ? sheetBytes(overview) : 0);
  const detailLimit = Math.max(1, Math.min(8, Math.floor(remaining / sheetBytes(source))));
  if (timestamps) {
    // A late single-tier layout can arrive while already hovering. Fetch the
    // hovered sheet immediately instead of also warming the start of the video.
    return useSheets(generation, source, frame, detailLimit, {
      tier: "detail", preload: frame.value === null ? 1 : 0, retryRatio: ratio,
    });
  }
  const detail = useSheets(generation, source, frame, detailLimit, { tier: "detail", dwellRatio: ratio });

  const fallback = shallowRef<Sheet>();
  let started = false;
  let disposed = false;
  function loadOverview() {
    if (!overview || started) return;
    started = true;
    void loadSheet(generation, "overview", 0, overview).then((image) => {
      if (!disposed) fallback.value = image;
    }).catch(() => { /* Other tiers remain usable without the overview. */ });
  }
  if (!preload) loadOverview();
  onScopeDispose(() => {
    disposed = true;
    fallback.value = undefined;
  });

  // The resolver only supplies medium grids with matching sampling. Share the
  // exact frame number even though each tier packs different numbers per sheet.
  const mediumFrame = computed(() => detail.value ? null : frame.value);
  const preview = medium && useSheets(generation, medium, mediumFrame, mediumLimit, {
    tier: "medium", preload, onFailure: loadOverview,
  });

  return computed(() => {
    if (frame.value === null) return null;
    if (detail.value) return detail.value;
    if (preview?.value) return preview.value;
    const value = ratio();
    return overview && fallback.value && value !== null
      ? crop(fallback.value, overview, frameAt(value, overview))
      : null;
  });
}
