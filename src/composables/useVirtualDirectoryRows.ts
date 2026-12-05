import { computed, nextTick, ref, type Ref } from "vue";

const overscan = 5;

export const useVirtualDirectoryRows = <T extends { path: string; name: string }>({
  entries,
  rowsEl,
  viewportTop,
  viewportHeight,
  entryHeight,
  entryGap,
}: {
  entries: () => readonly T[];
  rowsEl: Readonly<Ref<HTMLElement | null>>;
  viewportTop: Readonly<Ref<number>>;
  viewportHeight: Readonly<Ref<number>>;
  entryHeight: number;
  entryGap: number;
}) => {
  const entryStride = entryHeight + entryGap;
  const focusedRowKey = ref<string | null>(null);
  const rowsHeight = computed(() => Math.max(0, entries().length * entryStride - entryGap));
  const directoryRows = computed(() => {
    const occurrences = new Map<string, number>();
    return entries().map((file, index) => {
      // DLNA entries can point to the same URL, even with the same name.
      const identity = JSON.stringify([file.path, file.name]);
      const occurrence = occurrences.get(identity) ?? 0;
      occurrences.set(identity, occurrence + 1);
      return { file, index, rowKey: `${identity}:${occurrence}` };
    });
  });
  const focusedRow = computed(() => {
    const key = focusedRowKey.value;
    return key === null ? undefined : directoryRows.value.find((row) => row.rowKey === key);
  });

  const renderedRows = computed(() => {
    const items = directoryRows.value;
    const top = viewportTop.value;
    const bottom = top + viewportHeight.value;
    const start = Math.min(items.length, Math.max(0, Math.floor(top / entryStride) - overscan));
    const end = Math.min(items.length, Math.max(0, Math.ceil(bottom / entryStride) + overscan));
    const rows = items.slice(start, end);

    // Keep a focused button mounted if manual scrolling takes it out of view.
    const focused = focusedRow.value;
    if (focused && (focused.index < start || focused.index >= end)) {
      if (focused.index < start) rows.unshift(focused);
      else rows.push(focused);
    }
    return rows;
  });

  const onListFocusOut = (event: FocusEvent) => {
    if (!(event.relatedTarget instanceof Node) || !rowsEl.value?.contains(event.relatedTarget)) {
      focusedRowKey.value = null;
    }
  };

  const onEntryTab = async (
    event: KeyboardEvent,
    index: number,
    scrollToEntry: (index: number) => void,
  ) => {
    if (event.metaKey || event.ctrlKey || event.altKey) return;
    const nextIndex = index + (event.shiftKey ? -1 : 1);
    if (nextIndex < 0 || nextIndex >= entries().length) return;
    const nextButton = () => rowsEl.value?.querySelector<HTMLButtonElement>(
      `[data-entry-index="${nextIndex}"]`,
    );
    if (nextButton()) return;

    event.preventDefault();
    scrollToEntry(nextIndex);
    await nextTick();
    nextButton()?.focus({ preventScroll: true });
  };

  return { renderedRows, rowsHeight, entryStride, focusedRowKey, onListFocusOut, onEntryTab };
};
