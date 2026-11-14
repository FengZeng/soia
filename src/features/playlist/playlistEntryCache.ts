import type { PlaylistEntryDto } from "../../core-client/generated/PlaylistEntryDto";
import type { PlaylistSummaryDto } from "../../core-client/generated/PlaylistSummaryDto";
import type { PlaylistReaderController } from "./playlistReaderController";

const PAGE_SIZE = 200;

type EntryCollection = {
    revision: number;
    total: number;
    entries?: PlaylistEntryDto[];
    loading?: Promise<PlaylistEntryDto[] | null>;
};

/** Loads only requested collections and discards pages invalidated by a newer snapshot. */
export const createPlaylistEntryCache = (
    reader: Pick<PlaylistReaderController, "getEntriesPage">,
) => {
    const collections = new Map<string, EntryCollection>();
    let disposed = false;

    const updateSummaries = (summaries: PlaylistSummaryDto[]) => {
        const ids = new Set(summaries.map((summary) => summary.id));
        for (const id of collections.keys()) {
            if (!ids.has(id)) collections.delete(id);
        }
        for (const summary of summaries) {
            const current = collections.get(summary.id);
            if (current?.revision === summary.revision && current.total === summary.entryCount) continue;
            collections.set(summary.id, {
                revision: summary.revision,
                total: summary.entryCount,
                entries: summary.entryCount === 0 ? [] : undefined,
            });
        }
    };

    const peek = (playlistId: string) => collections.get(playlistId)?.entries;

    const load = (playlistId: string, isWanted: () => boolean = () => true): Promise<PlaylistEntryDto[] | null> => {
        const collection = collections.get(playlistId);
        if (disposed || !collection) return Promise.resolve(null);
        if (collection.entries) return Promise.resolve(collection.entries);
        if (collection.loading) return collection.loading;
        const isCurrent = () => !disposed && isWanted() && collections.get(playlistId) === collection;
        const loading = (async () => {
            const entries: PlaylistEntryDto[] = [];
            while (entries.length < collection.total) {
                if (!isCurrent()) return null;
                const page = await reader.getEntriesPage(playlistId, entries.length, PAGE_SIZE);
                if (!isCurrent()) return null;
                if (page.playlistId !== playlistId || page.playlistRevision !== collection.revision
                    || page.total !== collection.total || page.offset !== entries.length) return null;
                if (!page.entries.length) throw new Error("Playlist page ended before its reported total");
                entries.push(...page.entries);
                if (entries.length > collection.total) throw new Error("Playlist page exceeded its reported total");
            }
            if (!isCurrent()) return null;
            collection.entries = entries;
            return entries;
        })();
        collection.loading = loading;
        void loading.finally(() => {
            if (collection.loading === loading) collection.loading = undefined;
        }).catch(() => {});
        return loading;
    };

    const dispose = () => {
        disposed = true;
        collections.clear();
    };

    return { updateSummaries, peek, load, dispose };
};
