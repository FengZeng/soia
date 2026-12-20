import { computed, type Ref } from "vue";
import type { HistoryEntry } from "../types/history";
import type { PlaylistEntry } from "../types/playlist";
import { normalizePlaybackKey } from "../utils/playbackDisplay";

export const usePlaylistEntriesWithProgress = (
    orderedPlaylist: Readonly<Ref<PlaylistEntry[]>>,
    historyEntries: Readonly<Ref<HistoryEntry[]>>,
) => {
    const progress = computed(() => {
        const ratioByPath = new Map<string, number>();
        historyEntries.value.forEach((entry) => {
            const { duration, lastPosition, path } = entry;
            const ratio = Number.isFinite(duration) && duration > 0
                ? Math.max(0, Math.min(1, lastPosition / duration))
                : 0;
            // usePlaybackHistory already stores normalized paths.
            ratioByPath.set(path, ratio);
        });
        return ratioByPath;
    });

    // Normalize once per playlist change. Only rendered rows read the live
    // progress map, so playback ticks leave the closed drawer idle.
    return computed(() => orderedPlaylist.value.map((entry) => {
        const normalizedPath = normalizePlaybackKey(entry.path);
        return {
            ...entry,
            normalizedPath,
            get playedRatio() {
                return progress.value.get(normalizedPath) ?? 0;
            },
        };
    }));
};
