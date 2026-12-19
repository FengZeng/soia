import assert from "node:assert/strict";
import { setImmediate } from "node:timers/promises";
import { createRenderer, nextTick, ref } from "vue";
import { createPlaylistEntryCache } from "../src/features/playlist/playlistEntryCache";

const summary = (id: string, count: number, revision = 1) => ({
    id, name: id, createdAt: 1, orderIndex: 0, revision, entryCount: count, isProtected: false,
});
const snapshot = (summaries: ReturnType<typeof summary>[], revision = 1, loopMode = "list") => ({
    playlists: summaries, collectionRevision: revision, playbackPlaylistId: null,
    loopMode, sortMode: "added", isLoopOne: false,
});
const entries = (id: string, count: number) => Array.from({ length: count }, (_, index) => ({
    id: `${id}-${index}`, playbackKey: `/${id}/${index}.mp4`, title: null,
    artworkRef: null, addedAt: index, orderIndex: index, revision: 1,
}));
const deferred = <T>() => {
    let resolve!: (value: T) => void;
    const promise = new Promise<T>((done) => { resolve = done; });
    return { promise, resolve };
};
const waitFor = async (condition: () => boolean) => {
    for (let attempt = 0; attempt < 100; attempt += 1) {
        await nextTick();
        if (condition()) return;
        await setImmediate();
    }
    assert.fail("Playlist state did not settle");
};

// A new snapshot invalidates an outstanding page; no partial old collection is cached.
{
    const oldPage = deferred<any>();
    const cache = createPlaylistEntryCache({ getEntriesPage: () => oldPage.promise });
    cache.updateSummaries([summary("a", 1)]);
    const first = cache.load("a");
    assert.equal(cache.load("a"), first, "same revision must share its pending request");
    cache.updateSummaries([summary("a", 0, 2)]);
    oldPage.resolve({ playlistId: "a", playlistRevision: 1, total: 1, offset: 0, entries: entries("a", 1) });
    assert.equal(await first, null);
    assert.deepEqual(cache.peek("a"), []);
    cache.dispose();
}

// Stop requesting later pages as soon as a collection is no longer visible.
{
    const pending = deferred<any>();
    let visible = true;
    let calls = 0;
    const cache = createPlaylistEntryCache({ getEntriesPage: () => { calls += 1; return pending.promise; } });
    cache.updateSummaries([summary("a", 450)]);
    const loading = cache.load("a", () => visible);
    visible = false;
    pending.resolve({ playlistId: "a", playlistRevision: 1, total: 450, offset: 0, entries: entries("a", 200) });
    assert.equal(await loading, null);
    assert.equal(calls, 1);
    assert.equal(cache.peek("a"), undefined);
    cache.dispose();
}

let current = snapshot([summary("a", 450), summary("b", 1)]);
const rows = new Map([["a", entries("a", 450)], ["b", entries("b", 1)]]);
const pageCalls: { playlistId: string; offset: number }[] = [];
let snapshotCalls = 0;
let failPages = false;
let subscription: ((value: typeof current) => void) | null = null;
let snapshotGate: ReturnType<typeof deferred<typeof current>> | null = null;
let unsubscribed = false;
const deletions: unknown[] = [];
const client = {
    getSnapshot: async () => {
        snapshotCalls += 1;
        return snapshotGate ? await snapshotGate.promise : current;
    },
    subscribe: (listener: typeof subscription) => {
        subscription = listener;
        return () => { unsubscribed = true; subscription = null; };
    },
    getEntriesPage: async (request: { playlistId: string; offset: number; limit: number }) => {
        pageCalls.push(request);
        if (failPages) throw new Error("page failed");
        const collection = current.playlists.find((item) => item.id === request.playlistId)!;
        return {
            playlistId: request.playlistId, playlistRevision: collection.revision,
            total: collection.entryCount, offset: request.offset,
            entries: rows.get(request.playlistId)!.slice(request.offset, request.offset + request.limit),
        };
    },
    mutate: async (mutation: { type: string; loopMode?: string }) => {
        if (mutation.type === "setLoopMode") current = { ...current, loopMode: mutation.loopMode! };
        return { playlist: null, collectionRevision: current.collectionRevision };
    },
    deleteConfirmed: async (request: { playlistId: string; expectedCollectionRevision: number }, token: string | null) => {
        deletions.push([request, token]);
        if (request.expectedCollectionRevision !== current.collectionRevision) throw new Error("revision conflict");
        current = snapshot(current.playlists.filter((item) => item.id !== request.playlistId), current.collectionRevision + 1);
        return 1;
    },
    playEntry: async () => ({ accepted: true }),
};
(globalThis as any).__playlistStorageClient = client;
const { usePlaylistState } = await import("../src/composables/usePlaylistState");
const renderer = createRenderer({
    createElement: () => ({}), createText: () => ({}), createComment: () => ({}),
    insert: () => {}, remove: () => {}, setText: () => {}, setElementText: () => {},
    parentNode: () => null, nextSibling: () => null, patchProp: () => {},
});
const isOpen = ref(false);
let state!: ReturnType<typeof usePlaylistState>;
const app = renderer.createApp({ setup: () => { state = usePlaylistState(isOpen); return () => null; } });
app.mount({});
try {
    await Promise.all([state.loadFromCore(), state.loadFromCore()]);
    assert.equal(snapshotCalls, 1, "concurrent refreshes should coalesce");
    assert.equal(pageCalls.length, 0, "startup must load summaries only");
    state.applyPersistedState({ activePlaylistId: "a" });
    await nextTick();
    assert.equal(pageCalls.length, 0, "restoring selection must not load a closed drawer");
    assert.equal(state.playlists.value[0].entryCount, 450);

    isOpen.value = true;
    await waitFor(() => state.activePlaylist.value?.entries.length === 450 && !state.isLoadingEntries.value);
    assert.deepEqual(pageCalls.map((call) => call.offset), [0, 200, 400]);
    assert.ok(pageCalls.every((call) => call.playlistId === "a"));
    assert.equal(state.orderedPlaylist.value[0].path, "/a/449.mp4", "global added sorting is retained");

    const beforePreferences = pageCalls.length;
    current = { ...current, loopMode: "shuffle" };
    subscription!(current);
    await state.loadFromCore();
    assert.equal(state.loopMode.value, "shuffle");
    assert.equal(pageCalls.length, beforePreferences, "preference updates must reuse cached pages");

    current = snapshot([summary("a", 450), summary("b", 1, 2)], 2);
    subscription!(current);
    await state.loadFromCore();
    assert.equal(pageCalls.length, beforePreferences, "an unopened collection must remain unloaded after edits");
    subscription!(snapshot([summary("a", 1)], 1));
    await state.loadFromCore();
    assert.deepEqual(state.playlists.value.map((item) => item.id), ["a", "b"]);
    assert.equal(state.playlists.value[0].entryCount, 450, "older structural snapshots must be ignored");

    state.enterPlaylist("b");
    await waitFor(() => state.activePlaylist.value?.entries.length === 1 && !state.isLoadingEntries.value);
    const beforeReturning = pageCalls.length;
    state.enterPlaylist("a");
    await waitFor(() => !state.isLoadingEntries.value);
    assert.equal(pageCalls.length, beforeReturning, "returning to a cached collection must not refetch pages");

    current = snapshot([summary("a", 1, 2), summary("b", 1, 2)], 3);
    rows.set("a", entries("a", 1));
    failPages = true;
    subscription!(current);
    await waitFor(() => state.entryLoadError.value && !state.isLoadingEntries.value);
    failPages = false;
    await state.loadActiveEntries();
    assert.equal(state.entryLoadError.value, false);
    assert.equal(state.activePlaylist.value?.entries.length, 1, "failed pages must be retryable");

    // An event received during a summary request triggers one follow-up read.
    const pendingSnapshot = deferred<typeof current>();
    snapshotGate = pendingSnapshot;
    const refreshing = state.loadFromCore();
    await nextTick();
    const older = current;
    current = snapshot([summary("a", 1, 2), summary("b", 1, 2), summary("c", 1)], 4, "shuffle");
    rows.set("c", entries("c", 1));
    state.activePlaylistId.value = "c";
    subscription!(current);
    snapshotGate = null;
    pendingSnapshot.resolve(older);
    await refreshing;
    assert.equal(state.loopMode.value, "shuffle");
    assert.equal(state.activePlaylistId.value, "c", "an obsolete response must not clear a newly selected collection");
    state.enterPlaylist("a");

    // Local writes also request a fresh summary when a subscription event is missed.
    const beforeMutation = current;
    const mutationSnapshot = deferred<typeof current>();
    snapshotGate = mutationSnapshot;
    const initialRefresh = state.loadFromCore();
    await nextTick();
    const changingMode = state.togglePlaylistLoop(async () => {});
    await nextTick();
    snapshotGate = null;
    mutationSnapshot.resolve(beforeMutation);
    await Promise.all([initialRefresh, changingMode]);
    assert.equal(state.loopMode.value, "list");

    current = snapshot([summary("b", 1, 2)], 5);
    subscription!(current);
    await state.loadFromCore();
    assert.equal(state.activePlaylistId.value, null);
    assert.equal(state.isLoadingEntries.value, false);

    // A stale confirmation cannot silently delete the current version. Even a
    // missed snapshot must be refreshed before the next confirmation.
    await assert.rejects(state.deletePlaylist("b", 1, null));
    await assert.rejects(state.deletePlaylist("favorites", 1, null));
    assert.equal(deletions.length, 0);
    current = snapshot([summary("b", 1, 3)], 6);
    await assert.rejects(state.deletePlaylist("b", 2, "old"), /revision conflict/);
    assert.equal(state.findPlaylistById("b")?.coreRevision, 3);
    assert.equal(await state.deletePlaylist("b", 3, "new"), 1);
    assert.equal(state.findPlaylistById("b"), null);
    assert.deepEqual(deletions, [
        [{ type: "delete", playlistId: "b", expectedPlaylistRevision: 2, expectedCollectionRevision: 5 }, "old"],
        [{ type: "delete", playlistId: "b", expectedPlaylistRevision: 3, expectedCollectionRevision: 6 }, "new"],
    ]);
} finally {
    app.unmount();
}
assert.equal(unsubscribed, true);
console.log("Playlist storage checks passed.");
