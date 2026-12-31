import { invoke } from "@tauri-apps/api/core";
import { computed, onMounted, onUnmounted, ref, shallowRef, watch, type Ref } from "vue";
import type { HistoryEntry } from "../types/history";
import type { NetworkPlayRequest } from "../types/network";
import type { PlaybackEventIdentity, PlaybackLoadCancelledPayload, PlaybackLoadPreparedPayload, PlaybackLoadStartedPayload, SeekPreviewLayout } from "../types/events";
import type { PlaylistSourceClient } from "../core-client/PlaylistSourceClient";
import type { PlayerApi } from "./usePlaybackController";
import {
    usePlaybackLoadingState,
    type PlaybackLoadingState,
    type SourceLoadState,
} from "./usePlaybackLoadingState";
import { loadUiState } from "./useUiStateStore";
import { isReceiverKey } from "../utils/playbackDisplay";
import { bilibiliPartKey } from "../utils/bilibili";
import { isLikelyLivePlaybackSource } from "../utils/livePlayback";
import {
    ALLOW_URL_INPUT_DURING_PLAYBACK_SETTING_LABEL,
    DISABLE_SUBTITLES_SETTING_LABEL,
    ENABLE_COMPACT_MODE_SETTING_LABEL,
    PLAYBACK_TITLE_SETTING_LABEL,
    SETTINGS_UPDATED_EVENT,
    WALLPAPER_MODE_SETTING_LABEL,
    type PlaybackTitleMode,
} from "../mock/settings";

type TracksApi = {
    resetTracks: () => void;
};

type HistoryApi = {
    isCastOutput: Readonly<Ref<boolean>>;
    wasLivePlayback: (path: string) => boolean;
    recordStop: (
        path: string,
        position: number,
        duration: number,
        title?: string,
        isLivePlayback?: boolean,
    ) => Promise<void>;
    updateTitle: (path: string, title: string) => void;
};

type PlaybackRequestOptions = {
    isLivePlayback?: boolean;
};

type PendingPlaybackRequest = {
    id: number;
    contextId: string;
    key: string;
    sourceKeys: Set<string>;
    hasStartedLoad: boolean;
    hasPreparedLoad: boolean;
    continuingPlaylist?: boolean;
    retry: () => Promise<unknown>;
};

type PlaylistCreationConfirmation = {
    shouldCreate: boolean;
    name: string;
};

type NowPlayingApi = {
    clearArtwork: () => void;
    clearNowPlaying: () => void;
};

type UsePlaybackFlowOptions = {
    isMacOS: boolean;
    player: PlayerApi;
    playlistSourceClient: PlaylistSourceClient;
    tracks: TracksApi;
    history: HistoryApi;
    nowPlaying: NowPlayingApi;
    hideAllMenus: () => void;
    isInfoOpen: Ref<boolean>;
    loadingState?: PlaybackLoadingState;
    onPlaybackIntent?: () => void | Promise<void>;
    restoreWindowAfterStop?: (isCurrentStop: () => boolean) => Promise<void>;
    requestPlaylistCreation?: (request: {
        defaultName: string;
        itemCount: number;
        sourceLabel?: string;
    }) => Promise<PlaylistCreationConfirmation>;
    onPlaylistCreated?: (playlistId: string) => void | Promise<void>;
};

type StoredSettingGroup = {
    title: string;
    items: Array<{ label: string; value: string }>;
};

type PlaybackPreferences = {
    playbackTitleMode: PlaybackTitleMode;
    compactModeEnabled: boolean;
    wallpaperModeEnabled: boolean;
    subtitlesDisabled: boolean;
};

const DEFAULT_PLAYBACK_PREFERENCES: PlaybackPreferences = {
    playbackTitleMode: "Show",
    compactModeEnabled: false,
    wallpaperModeEnabled: false,
    subtitlesDisabled: false,
};
const SINGLE_ENTRY_PLAYLIST_VOD_DURATION_SECONDS = 5 * 60;

const normalizePlaybackTitleMode = (
    value?: string | null,
): PlaybackTitleMode => {
    const normalized = value?.trim().toLowerCase();
    if (normalized === "editable" || normalized === "on") {
        return "Editable";
    }
    if (normalized === "hidden") {
        return "Hidden";
    }
    return "Show";
};

const parsePlaybackPreferences = (
    groups?: StoredSettingGroup[],
): PlaybackPreferences => {
    const items = groups?.flatMap((group) => group.items) ?? [];
    const getValue = (label: string) =>
        items.find((item) => item.label === label)?.value;

    const playbackTitleModeValue = normalizePlaybackTitleMode(
        getValue(PLAYBACK_TITLE_SETTING_LABEL) ??
            getValue(ALLOW_URL_INPUT_DURING_PLAYBACK_SETTING_LABEL),
    );
    const compactModeValue = getValue(ENABLE_COMPACT_MODE_SETTING_LABEL) ?? "On";
    const wallpaperModeValue = getValue(WALLPAPER_MODE_SETTING_LABEL) ?? "Disable";
    const subtitlesDisabledValue =
        getValue(DISABLE_SUBTITLES_SETTING_LABEL) ?? "Off";

    return {
        playbackTitleMode: playbackTitleModeValue,
        compactModeEnabled: compactModeValue === "On",
        wallpaperModeEnabled: wallpaperModeValue === "Enable",
        subtitlesDisabled: subtitlesDisabledValue === "On",
    };
};

export const usePlaybackFlow = ({
    isMacOS,
    player,
    playlistSourceClient,
    tracks,
    history,
    nowPlaying,
    hideAllMenus,
    isInfoOpen,
    loadingState,
    onPlaybackIntent,
    restoreWindowAfterStop,
    requestPlaylistCreation,
    onPlaylistCreated,
}: UsePlaybackFlowOptions) => {
    const playbackLoading = loadingState ?? usePlaybackLoadingState();
    const {
        isLoading,
        loadingUrl,
        failedUrl,
        clearLoadError,
        beginLoading,
        finishLoading,
        failLoading,
        applySourceLoadState,
    } = playbackLoading;
    let loadRequestId = 0;
    let currentLoadContextId: string | null = null;
    let currentLoadGeneration: number | null = null;
    let currentLoadKey: string | null = null;
    let minimumSourceRevision: number | null = null;
    let completedLoadGeneration: number | null = null;
    let receiverAcceptedGeneration: number | null = null;
    let latestSourceLoadState: SourceLoadState | null = null;
    const preparedLoad = shallowRef<PlaybackLoadPreparedPayload>();
    // A cast can return to its paused local copy. Defer the lookup until
    // local playback, without delaying file-loaded or starting a second load.
    watch([preparedLoad, history.isCastOutput], async ([load, casting]) => {
        if (casting || !load?.seekPreviewPending) return;
        const { generation } = load;
        preparedLoad.value = { ...load, seekPreviewPending: false };
        try {
            const seekPreview = await invoke<SeekPreviewLayout>("get_seek_preview_layout", { generation });
            if (preparedLoad.value?.generation === generation) {
                preparedLoad.value = { ...preparedLoad.value, seekPreview };
            }
        } catch {
            // Unavailable previews leave the seek time usable.
        }
    });
    const seekPreview = computed(() => {
        const load = preparedLoad.value;
        if (!load?.seekPreview || load.playbackKey !== player.state.media.url || player.state.media.isLivePlayback) {
            return undefined;
        }
        return { generation: load.generation, ...load.seekPreview };
    });
    const cancelledSourceKeys = new Set<string>();
    let highestPlaybackGeneration = -1;
    let cancelledGeneration = -1;
    let pendingLoadRequest: PendingPlaybackRequest | null = null;
    let failedLoadRetry: (() => Promise<unknown>) | null = null;
    const pendingResume = ref<{ url: string; position: number; castAccepted?: boolean } | null>(null);
    const castMirrorPending = computed(() => pendingResume.value?.castAccepted === true);
    const hideHistory = ref(false);
    const playbackPreferences = ref<PlaybackPreferences>({
        ...DEFAULT_PLAYBACK_PREFERENCES,
        compactModeEnabled: true,
        wallpaperModeEnabled: false,
    });
    const preferredTitleByUrl = new Map<string, string>();
    const preferredTitleByResourceKey = new Map<string, string>();
    const livePlaybackKeys = new Set<string>();
    const nonLivePlaybackKeys = new Set<string>();
    const livePlaybackPlaylistEntryCounts = new Map<string, number>();
    const hlsTimeline = ref<PlaybackEventIdentity["hls"]>();
    // Direct IPTV links lose the importing M3U's live hint when reopened.
    // Only a confirmed HLS recording can clear an existing live history flag.
    const historyLiveStatus = computed(() =>
        hlsTimeline.value?.isLive ?? (player.state.media.isLivePlayback || undefined),
    );
    const canSeek = computed(() => {
        const hls = hlsTimeline.value;
        if (!hls || history.isCastOutput.value) return !player.state.media.isLivePlayback;
        const duration = player.state.playback.duration;
        return hls.seekable && Number.isFinite(duration) && duration > 0;
    });
    const playlistSourceClientId = typeof crypto !== "undefined" && crypto.randomUUID
        ? `desktop-playlist-source-${crypto.randomUUID()}`
        : `desktop-playlist-source-${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;

    const updatePlaybackPreferences = (groups?: StoredSettingGroup[]) => {
        playbackPreferences.value = parsePlaybackPreferences(groups);
    };

    const loadPlaybackPreferences = async () => {
        const stored = await loadUiState<{
            settings?: {
                groups?: StoredSettingGroup[];
            };
        }>();
        updatePlaybackPreferences(stored?.settings?.groups);
    };

    const onSettingsUpdated = (event: Event) => {
        const customEvent = event as CustomEvent<{ groups?: StoredSettingGroup[] }>;
        updatePlaybackPreferences(customEvent.detail?.groups);
    };

    const triggerPlaybackIntent = async () => {
        await onPlaybackIntent?.();
    };

    const resetPlaybackTimeline = () => {
        hlsTimeline.value = undefined;
        player.state.media.isFileLoaded = false;
        player.state.playback.currentTime = 0;
        player.state.playback.duration = 0;
        player.state.playback.bufferedTime = 0;
    };

    const rememberNonLivePlaybackSource = (path: string) => {
        if (!path) return;
        nonLivePlaybackKeys.add(path);
        livePlaybackKeys.delete(path);
        livePlaybackPlaylistEntryCounts.delete(path);
    };

    const updateLivePlaybackForDuration = (duration: number) => {
        // A live HLS rendition may have a long DVR window, even inside a one-entry M3U.
        if (hlsTimeline.value || !player.state.media.isLivePlayback) return;
        if (
            !Number.isFinite(duration) ||
            duration <= SINGLE_ENTRY_PLAYLIST_VOD_DURATION_SECONDS
        ) {
            return;
        }
        const playbackKey = player.state.media.url;
        if (livePlaybackPlaylistEntryCounts.get(playbackKey) !== 1) return;
        player.state.media.isLivePlayback = false;
        rememberNonLivePlaybackSource(playbackKey);
    };

    const shouldTreatAsLivePlayback = (
        playbackKey: string,
        options?: PlaybackRequestOptions,
    ) => {
        if (typeof options?.isLivePlayback === "boolean") {
            return options.isLivePlayback;
        }
        if (nonLivePlaybackKeys.has(playbackKey)) return false;
        return (
            livePlaybackKeys.has(playbackKey) ||
            history.wasLivePlayback(playbackKey) ||
            isLikelyLivePlaybackSource(playbackKey)
        );
    };

    const resourceKeyFromUrl = (value: string) => {
        const raw = value.trim();
        if (!raw) return "";
        try {
            const parsed = new URL(raw);
            const pathname = decodeURIComponent(parsed.pathname || "").trim();
            if (!pathname) return parsed.origin.toLowerCase();
            const baseKey = `${parsed.origin}${pathname}`.toLowerCase();
            const hostname = parsed.hostname.toLowerCase();
            const isYouTubeHost =
                hostname === "youtube.com" ||
                hostname === "www.youtube.com" ||
                hostname === "music.youtube.com";
            if (isYouTubeHost) {
                // YouTube identifies videos and playlists in the query string.
                // Dropping it aliases every `/watch` URL to the same preferred
                // title cache entry, causing next/previous to reuse the old title.
                const identity = ["v", "list"]
                    .map((name) => [name, parsed.searchParams.get(name)?.trim()] as const)
                    .filter((entry): entry is readonly [string, string] => !!entry[1])
                    .map(([name, queryValue]) =>
                        `${name}=${encodeURIComponent(queryValue)}`,
                    )
                    .join("&");
                if (identity) return `${baseKey}?${identity}`;
            }
            return baseKey;
        } catch {
            return raw.toLowerCase();
        }
    };

    const rememberPreferredTitle = (url: string, preferredTitle?: string) => {
        const normalizedPreferredTitle = preferredTitle?.trim() || "";
        if (!normalizedPreferredTitle) return "";
        const part = bilibiliPartKey(url);
        if (part) {
            preferredTitleByUrl.set(part, normalizedPreferredTitle);
            return normalizedPreferredTitle;
        }
        const fileNameFromUrl = (() => {
            try {
                const parsed = new URL(url);
                const pathname = decodeURIComponent(parsed.pathname || "");
                const segments = pathname.split("/").filter(Boolean);
                return segments.length ? segments[segments.length - 1] : "";
            } catch {
                const segments = url.split("/").filter(Boolean);
                return segments.length ? segments[segments.length - 1] : "";
            }
        })();
        const extensionMatch = fileNameFromUrl.match(/(\.[a-z0-9]{1,8})$/i);
        const normalizedWithExtension =
            !/\.[a-z0-9]{1,8}$/i.test(normalizedPreferredTitle) && extensionMatch
                ? `${normalizedPreferredTitle}${extensionMatch[1]}`
                : normalizedPreferredTitle;
        preferredTitleByUrl.set(url, normalizedWithExtension);
        const key = resourceKeyFromUrl(url);
        if (key) preferredTitleByResourceKey.set(key, normalizedWithExtension);
        return normalizedWithExtension;
    };

    const applyResolvedMediaTitle = (
        url: string,
        title: string | null | undefined,
        requestedKey: string,
        preferredTitle?: string,
    ) => {
        if (!url || player.state.media.url !== url) return;
        const normalizedTitle = title?.trim() || "";
        if (!normalizedTitle) {
            const part = bilibiliPartKey(url);
            if (preferredTitle?.trim() && (!part || part === bilibiliPartKey(requestedKey))) {
                player.state.media.title = rememberPreferredTitle(url, preferredTitle);
            }
            return;
        }
        player.state.media.title = rememberPreferredTitle(url, normalizedTitle);
        history.updateTitle(url, player.state.media.title);
    };

    const resetFailedPlayback = () => {
        pendingResume.value = null;
        player.state.media.isFileLoaded = false;
        player.state.playback.isPlaying = false;
        player.state.playback.isBuffering = false;
        player.state.playback.downloadSpeedBps = 0;
        tracks.resetTracks();
        nowPlaying.clearNowPlaying();
        hideHistory.value = false;
    };

    const beginPlaybackRequest = (sources: string[], retry: () => Promise<unknown>) => {
        const id = ++loadRequestId;
        const request: PendingPlaybackRequest = {
            id,
            contextId: `${playlistSourceClientId}-${id}`,
            key: sources[0]?.trim() || "",
            sourceKeys: new Set([sources[0]?.trim() || ""]),
            hasStartedLoad: false,
            hasPreparedLoad: false,
            retry,
        };
        pendingLoadRequest = request;
        currentLoadContextId = request.contextId;
        currentLoadGeneration = null;
        currentLoadKey = null;
        minimumSourceRevision = null;
        completedLoadGeneration = null;
        preparedLoad.value = undefined;
        cancelledSourceKeys.clear();
        failedLoadRetry = null;
        clearLoadError();
        return request;
    };

    const onLoadError = (error: unknown, request: PendingPlaybackRequest) => {
        if (request.id !== loadRequestId) return;
        failedLoadRetry = request.retry;
        pendingLoadRequest = null;
        failLoading(request.key, error);
        resetFailedPlayback();
    };

    const rememberCancelledSources = (key: string | null, generation: number | null) => {
        for (const source of [key, currentLoadKey, preparedLoad.value?.playbackKey, loadingUrl.value, player.state.media.url, ...(pendingLoadRequest?.sourceKeys ?? [])]) {
            if (source) cancelledSourceKeys.add(source);
        }
        if (generation !== null) {
            cancelledGeneration = Math.max(cancelledGeneration, generation);
            highestPlaybackGeneration = Math.max(highestPlaybackGeneration, generation);
        }
    };

    const resetCancelledLoad = (key: string | null, generation: number | null) => {
        rememberCancelledSources(key, generation);
        const media = player.state.media;
        if (key && isReceiverKey(key)) {
            if (media.lastLoadedUrl === key) media.lastLoadedUrl = "";
            if (media.url === key) {
                media.url = "";
                media.title = "";
                media.isLivePlayback = false;
                resetPlaybackTimeline();
            }
        }
        loadRequestId += 1;
        pendingLoadRequest = null;
        currentLoadContextId = null;
        currentLoadGeneration = null;
        currentLoadKey = null;
        minimumSourceRevision = null;
        completedLoadGeneration = null;
        preparedLoad.value = undefined;
        failedLoadRetry = null;
        finishLoading();
        clearLoadError();
        resetFailedPlayback();
    };

    const onLoadSuperseded = (request: PendingPlaybackRequest) => {
        if (request.id !== loadRequestId) return;
        resetCancelledLoad(request.key, currentLoadGeneration);
    };

    const onPlaybackLoadCancelled = ({ generation, playbackKey, requestId }: PlaybackLoadCancelledPayload) => {
        const isLocalRequest = requestId?.startsWith(`${playlistSourceClientId}-`);
        if (isLocalRequest) {
            if (requestId !== currentLoadContextId) return;
            if (currentLoadGeneration !== null && generation !== currentLoadGeneration) return;
        } else if (
            pendingLoadRequest || currentLoadContextId || generation !== currentLoadGeneration
        ) {
            return;
        }
        resetCancelledLoad(playbackKey, generation);
    };

    const applyActiveSourceLoadState = (state: SourceLoadState) => {
        if (currentLoadGeneration === null) return;
        if (minimumSourceRevision !== null && (state.revision === undefined || state.revision < minimumSourceRevision)) return;
        const sourceKey = state.loadingKey || loadingUrl.value || player.state.media.url;
        if (cancelledSourceKeys.has(sourceKey)) return;
        if (state.loading && (completedLoadGeneration === currentLoadGeneration ||
            receiverAcceptedGeneration === currentLoadGeneration)) return;
        if (pendingLoadRequest) {
            // Started supplies the snapshot revision boundary; prepared also binds
            // the canonical source before success events may update loaded/history.
            if (!pendingLoadRequest.hasStartedLoad && !pendingLoadRequest.hasPreparedLoad) return;
            if (state.loadingKey && !pendingLoadRequest.sourceKeys.has(state.loadingKey)) return;
        }
        if (!applySourceLoadState(state, player.state.media.url)) return;
        if (pendingLoadRequest) {
            failedLoadRetry = pendingLoadRequest.hasPreparedLoad ? null : pendingLoadRequest.retry;
        } else if (preparedLoad.value) {
            failedLoadRetry = null;
        }
        // A command result may arrive after mpv has already failed to open it.
        loadRequestId += 1;
        pendingLoadRequest = null;
        // Keep the Core identity for same-generation recovery or a later Stop cancellation.
        resetFailedPlayback();
    };

    const onSourceLoadState = (state: SourceLoadState) => {
        if (
            state.revision !== undefined && latestSourceLoadState?.revision !== undefined &&
            state.revision < latestSourceLoadState.revision
        ) return;
        latestSourceLoadState = { ...state };
        applyActiveSourceLoadState(state);
    };

    const isRetiredLoadGeneration = (generation: number) =>
        generation < highestPlaybackGeneration || generation <= cancelledGeneration ||
        (generation === highestPlaybackGeneration && currentLoadGeneration !== generation);

    const isUnrelatedContinuation = (generation: number, continuationOf?: number) =>
        continuationOf !== undefined && currentLoadGeneration !== continuationOf && currentLoadGeneration !== generation;

    const setEventSource = (playbackKey: string, isLocalRequest: boolean) => {
        // Core-driven navigation can reach file_loaded before mpv reports the new title.
        // A local Bilibili import can also resolve a collection link to a different video.
        if (player.state.media.url !== playbackKey && (!isLocalRequest || bilibiliPartKey(playbackKey))) {
            player.state.media.title = isReceiverKey(playbackKey) ? "DLNA" : resolveMediaTitle("", playbackKey);
        }
        player.state.media.url = playbackKey;
    };

    const resetExternalTimeline = (playbackKey: string) => {
        hlsTimeline.value = undefined;
        player.state.media.isLivePlayback = shouldTreatAsLivePlayback(playbackKey);
    };

    const onPlaybackLoadStarted = ({ generation, playbackKey, requestId, revision, continuationOf }: PlaybackLoadStartedPayload) => {
        if (isRetiredLoadGeneration(generation) || isUnrelatedContinuation(generation, continuationOf)) return;
        const isLocalRequest = requestId?.startsWith(`${playlistSourceClientId}-`);
        if (isLocalRequest && requestId !== currentLoadContextId) return;
        const isCurrentGeneration = generation === currentLoadGeneration;
        if (isCurrentGeneration && minimumSourceRevision !== null && revision < minimumSourceRevision) return;
        if (!isCurrentGeneration) {
            if (!isLocalRequest) resetExternalTimeline(playbackKey);
            if (!isLocalRequest && continuationOf === undefined) {
                loadRequestId += 1;
                pendingLoadRequest = null;
                currentLoadContextId = null;
                failedLoadRetry = null;
            }
            currentLoadGeneration = generation;
            preparedLoad.value = undefined;
            completedLoadGeneration = null;
            minimumSourceRevision = null;
            pendingResume.value = null;
            beginLoading(playbackKey);
        }
        highestPlaybackGeneration = Math.max(highestPlaybackGeneration, generation);
        minimumSourceRevision = Math.max(minimumSourceRevision ?? revision, revision);
        currentLoadKey = playbackKey;
        cancelledSourceKeys.clear();
        if (pendingLoadRequest) {
            pendingLoadRequest.hasStartedLoad = true;
            pendingLoadRequest.sourceKeys.add(playbackKey);
            if (!pendingLoadRequest.hasPreparedLoad) pendingLoadRequest.key = playbackKey;
            // Core starts the selected part only after the import commits.
            // Retrying a failed extraction must not create another playlist.
            if (pendingLoadRequest.continuingPlaylist) {
                const part = bilibiliPartKey(playbackKey);
                if (part) pendingLoadRequest.retry = () => playSource(playbackKey, preferredTitleByUrl.get(part));
            }
        }
        if (preparedLoad.value?.generation !== generation) {
            setEventSource(playbackKey, !!isLocalRequest);
            if (isLoading.value) loadingUrl.value = playbackKey;
        }
        if (latestSourceLoadState && completedLoadGeneration !== generation) {
            applyActiveSourceLoadState(latestSourceLoadState);
        }
    };

    const onPlaybackLoadPrepared = (load: PlaybackLoadPreparedPayload) => {
        const { playbackKey, resumePosition, requestId, generation, continuationOf, castAccepted } = load;
        if (isRetiredLoadGeneration(generation) || isUnrelatedContinuation(generation, continuationOf)) return;
        const isLocalRequest = requestId?.startsWith(`${playlistSourceClientId}-`);
        if (isLocalRequest) {
            if (requestId !== currentLoadContextId) return;
            if (pendingLoadRequest) {
                pendingLoadRequest.sourceKeys.add(playbackKey);
                pendingLoadRequest.key = playbackKey;
                pendingLoadRequest.hasPreparedLoad = true;
            }
        } else {
            // Core has accepted an external playback task. Its actual source must also
            // own file-loaded/history, and a pending local confirmation cannot override it.
            if (currentLoadGeneration !== generation && continuationOf === undefined) {
                loadRequestId += 1;
                pendingLoadRequest = null;
                currentLoadContextId = null;
                failedLoadRetry = null;
                beginLoading(playbackKey);
            }
        }
        if (currentLoadGeneration !== generation) {
            if (!isLocalRequest) resetExternalTimeline(playbackKey);
            minimumSourceRevision = null;
            completedLoadGeneration = null;
            if (continuationOf !== undefined) beginLoading(playbackKey);
        }
        cancelledSourceKeys.clear();
        highestPlaybackGeneration = Math.max(highestPlaybackGeneration, generation);
        currentLoadGeneration = generation;
        currentLoadKey = playbackKey;
        preparedLoad.value = load;
        setEventSource(playbackKey, !!isLocalRequest);
        loadingUrl.value = playbackKey;
        pendingResume.value = { url: playbackKey, position: resumePosition, ...(castAccepted && { castAccepted }) };
        if (castAccepted) {
            // The receiver has accepted this item. Its paused local copy can
            // still report file_loaded later, or fail without affecting the TV.
            receiverAcceptedGeneration = generation;
            finishLoading();
        }
    };

    const acceptPlaybackEvent = (identity: PlaybackEventIdentity | null | undefined) => {
        if (
            identity == null || !preparedLoad.value || identity.generation !== preparedLoad.value.generation ||
            identity.playbackKey !== preparedLoad.value.playbackKey
        ) return false;
        completedLoadGeneration = identity.generation;
        if (identity.receiverLive !== undefined && isReceiverKey(identity.playbackKey)) {
            player.state.media.isLivePlayback = identity.receiverLive;
        } else if (identity.hls) {
            hlsTimeline.value = identity.hls;
            player.state.media.isLivePlayback = identity.hls.isLive;
        }
        return true;
    };

    const playSource = async (
        keyOrUrl: string,
        preferredTitle?: string,
        options?: PlaybackRequestOptions,
    ) => {
        const requestedKey = keyOrUrl.trim();
        if (!requestedKey) return;
        const request = beginPlaybackRequest(
            [requestedKey],
            () => playSource(requestedKey, preferredTitle, options),
        );
        await triggerPlaybackIntent();
        if (request.id !== loadRequestId) return;
        resetPlaybackTimeline();
        hideHistory.value = true;
        nowPlaying.clearArtwork();
        tracks.resetTracks();
        player.state.media.url = requestedKey;
        player.state.media.isLivePlayback = shouldTreatAsLivePlayback(
            requestedKey,
            options,
        );
        player.state.media.title = rememberPreferredTitle(
            requestedKey,
            preferredTitle,
        );
        player.state.playback.isBuffering = false;
        player.state.playback.downloadSpeedBps = 0;
        player.state.playback.hwdecCurrent = "";
        beginLoading(requestedKey);
        const result = await player.loadPlaybackSource(
            requestedKey,
            preferredTitle?.trim() || undefined,
            request.contextId,
        ).catch((error) => onLoadError(error, request));
        if (!result || request.id !== loadRequestId) return;
        if (result.superseded) {
            onLoadSuperseded(request);
            return;
        }
        pendingLoadRequest = null;
        const playbackKey = result.playbackKey?.trim() || requestedKey;
        setEventSource(playbackKey, true);
        if (isLoading.value) {
            loadingUrl.value = playbackKey;
        }
        if (!hlsTimeline.value && result.isLivePlayback) {
            player.state.media.isLivePlayback = true;
        }
        applyResolvedMediaTitle(playbackKey, result.title, requestedKey, preferredTitle);
    };

    const playPath = async (
        path: string,
        preferredTitle?: string,
        options?: PlaybackRequestOptions,
    ) => {
        if (!path) return;
        await playSource(path, preferredTitle, options);
    };

    const confirmPlaylistCreation = async (
        defaultName: string,
        itemCount: number,
        sourceLabel?: string,
    ): Promise<PlaylistCreationConfirmation> => {
        if (!requestPlaylistCreation) {
            return { shouldCreate: true, name: defaultName };
        }
        return requestPlaylistCreation({ defaultName, itemCount, sourceLabel });
    };

    const continuePlaylistSourceOperation = async (
        action: { operationId: string; suggestedName: string; itemCount: number; sourceLabel: string | null },
        request: PendingPlaybackRequest,
    ) => {
        const confirmation = await confirmPlaylistCreation(
            action.suggestedName,
            action.itemCount,
            action.sourceLabel ?? undefined,
        );
        if (request.id !== loadRequestId) return;
        request.continuingPlaylist = true;
        const result = await playlistSourceClient.continue({
            clientId: request.contextId,
            operationId: action.operationId,
            createPlaylist: confirmation.shouldCreate,
            playlistName: confirmation.shouldCreate ? confirmation.name : null,
        });
        if (result.playlistId && request.id === loadRequestId) {
            try {
                await onPlaylistCreated?.(result.playlistId);
            } catch (error) {
                console.warn("playlist creation completed but the Desktop playlist view could not refresh", error);
            }
        }
        return result;
    };

    const preparePlaylistSourceOperation = async (
        sources: string[],
        preferredTitle?: string,
    ) => {
        const selectedSources = [...sources];
        const requestedKey = selectedSources[0]?.trim() || "";
        const request = beginPlaybackRequest(
            selectedSources,
            () => preparePlaylistSourceOperation(selectedSources, preferredTitle),
        );
        await triggerPlaybackIntent();
        if (request.id !== loadRequestId) return;
        resetPlaybackTimeline();
        hideHistory.value = true;
        nowPlaying.clearArtwork();
        tracks.resetTracks();
        player.state.media.url = requestedKey;
        player.state.media.isLivePlayback = shouldTreatAsLivePlayback(requestedKey);
        player.state.media.title = rememberPreferredTitle(
            requestedKey,
            preferredTitle,
        );
        beginLoading(requestedKey);
        const prepared = await playlistSourceClient.prepare({
            clientId: request.contextId,
            sources: selectedSources,
            preferredTitle: preferredTitle ?? null,
        }).catch((error) => onLoadError(error, request));
        if (!prepared || request.id !== loadRequestId) return;
        const result = prepared.type === "clientActionRequired"
            ? await continuePlaylistSourceOperation(prepared.action, request).catch(
                (error) => onLoadError(error, request),
            )
            : prepared.result;
        if (!result || request.id !== loadRequestId) return result;
        if (result.superseded) {
            onLoadSuperseded(request);
            return result;
        }
        pendingLoadRequest = null;
        const playbackKey = result.playbackKey?.trim() || requestedKey;
        const liveHint = prepared.type === "clientActionRequired"
            ? prepared.isLivePlayback ?? result.isLivePlayback
            : result.isLivePlayback;
        const playlistEntryCount = prepared.playlistEntryCount;
        if (playbackKey) setEventSource(playbackKey, true);
        // file_loaded can beat the command response. Its rendition takes precedence.
        if (!hlsTimeline.value) {
            const isLivePlayback = liveHint || history.wasLivePlayback(playbackKey);
            player.state.media.isLivePlayback = isLivePlayback;
            if (isLivePlayback) {
                livePlaybackKeys.add(playbackKey);
                nonLivePlaybackKeys.delete(playbackKey);
                if (playlistEntryCount !== null) {
                    livePlaybackPlaylistEntryCounts.set(
                        playbackKey,
                        playlistEntryCount,
                    );
                } else {
                    livePlaybackPlaylistEntryCounts.delete(playbackKey);
                }
            } else {
                rememberNonLivePlaybackSource(playbackKey);
            }
        }
        applyResolvedMediaTitle(playbackKey, result.title, requestedKey, preferredTitle);
        return result;
    };

    const openWithSelected = async (selected: string[]) => {
        if (!selected.length) {
            hideHistory.value = false;
            isLoading.value = false;
            return;
        }
        await preparePlaylistSourceOperation(selected);
    };

    const openWithFilePicker = async () => {
        hideHistory.value = true;
        const selected = await player.pickFiles();
        await openWithSelected(selected);
    };

    const openWithAutoPicker = async () => {
        hideHistory.value = true;
        const selected = await player.pickMediaPathsAuto();
        await openWithSelected(selected);
    };

    const requestOpenFilePicker = () => {
        if (isMacOS) {
            void openWithAutoPicker();
            return;
        }
        void openWithFilePicker();
    };

    const onLoadFile = async () => {
        if (!player.state.media.url) return;
        await preparePlaylistSourceOperation([player.state.media.url]);
        if (!player.state.media.isFileLoaded) {
            hideHistory.value = false;
        }
    };

    onMounted(() => {
        void loadPlaybackPreferences();
        if (typeof window === "undefined") return;
        window.addEventListener(SETTINGS_UPDATED_EVENT, onSettingsUpdated);
    });

    onUnmounted(() => {
        if (typeof window === "undefined") return;
        window.removeEventListener(SETTINGS_UPDATED_EVENT, onSettingsUpdated);
    });

    const onPlayHistory = async (entry: HistoryEntry) => {
        const preferredTitle = entry.title?.trim() || "";
        if (bilibiliPartKey(entry.path)) {
            await playPath(entry.path, preferredTitle);
            return;
        }
        await preparePlaylistSourceOperation([entry.path], preferredTitle);
    };

    const onPlayNetwork = async (payload: NetworkPlayRequest) => {
        const displayName = payload.displayName?.trim() || "";
        await preparePlaylistSourceOperation([payload.playbackKey], displayName);
    };

    const onUpdateUrl = (value: string) => {
        loadRequestId += 1;
        pendingResume.value = null;
        pendingLoadRequest = null;
        currentLoadContextId = null;
        currentLoadGeneration = null;
        currentLoadKey = null;
        minimumSourceRevision = null;
        completedLoadGeneration = null;
        preparedLoad.value = undefined;
        failedLoadRetry = null;
        clearLoadError();
        player.state.media.url = value;
        player.state.media.title = "";
        hlsTimeline.value = undefined;
        player.state.media.isLivePlayback = false;
        finishLoading();
        player.state.playback.isBuffering = false;
        player.state.playback.downloadSpeedBps = 0;
        player.state.playback.hwdecCurrent = "";
        nowPlaying.clearArtwork();
    };

    const resolveMediaTitle = (incomingTitle: string, currentUrl: string) => {
        const part = bilibiliPartKey(currentUrl);
        if (part) return preferredTitleByUrl.get(part) ?? incomingTitle.trim();
        const preferred = preferredTitleByUrl.get(currentUrl)?.trim() || "";
        if (preferred) return preferred;
        const preferredByKey =
            preferredTitleByResourceKey
                .get(resourceKeyFromUrl(currentUrl))
                ?.trim() || "";
        if (preferredByKey) return preferredByKey;
        return incomingTitle.trim();
    };

    const onStopPlayback = async () => {
        const wasCasting = history.isCastOutput.value;
        const { url, title } = player.state.media;
        const isLivePlayback = historyLiveStatus.value;
        const { currentTime, duration } = player.state.playback;
        rememberCancelledSources(url, currentLoadGeneration);
        const stopRequestId = ++loadRequestId;
        const isCurrentStop = () => stopRequestId === loadRequestId;
        pendingResume.value = null;
        pendingLoadRequest = null;
        currentLoadContextId = null;
        currentLoadGeneration = null;
        currentLoadKey = null;
        minimumSourceRevision = null;
        completedLoadGeneration = null;
        preparedLoad.value = undefined;
        failedLoadRetry = null;
        clearLoadError();
        finishLoading();
        nowPlaying.clearNowPlaying();
        await player.stopPlayback();
        if (!isCurrentStop()) return false;
        // Stopping a receiver refreshes and saves its final position in Core.
        if (!wasCasting) {
            void history.recordStop(url, currentTime, duration, title, isLivePlayback).catch((error) => {
                console.warn("Failed to save playback history on stop", error);
            });
        }

        if (restoreWindowAfterStop) {
            try {
                await restoreWindowAfterStop(isCurrentStop);
            } catch (error) {
                console.warn("Failed to restore window after playback", error);
            }
            if (!isCurrentStop()) return false;
        }

        hideHistory.value = false;
        resetPlaybackTimeline();
        player.state.media.isLivePlayback = false;
        player.state.media.title = "";
        player.state.playback.isPlaying = false;
        player.state.playback.isBuffering = false;
        player.state.playback.downloadSpeedBps = 0;
        player.state.playback.videoBitrate = 0;
        player.state.playback.hwdecCurrent = "";
        tracks.resetTracks();
        hideAllMenus();
        isInfoOpen.value = false;
        return true;
    };

    const onRetryFailedLoad = async () => {
        const url = failedUrl.value;
        if (!url) return;
        if (failedLoadRetry) {
            await failedLoadRetry();
        } else {
            await playSource(url, preferredTitleByUrl.get(bilibiliPartKey(url) ?? url));
        }
    };

    const isLoadingForCurrentUrl = computed(
        () => isLoading.value && loadingUrl.value === player.state.media.url,
    );
    const playbackTitleMode = computed(
        () => playbackPreferences.value.playbackTitleMode,
    );
    const compactModeEnabled = computed(
        () => playbackPreferences.value.compactModeEnabled,
    );
    const wallpaperModeEnabled = computed(
        () => playbackPreferences.value.wallpaperModeEnabled,
    );
    const subtitlesDisabled = computed(
        () => playbackPreferences.value.subtitlesDisabled,
    );

    return {
        isLoading,
        loadingUrl,
        pendingResume,
        castMirrorPending,
        seekPreview,
        canSeek,
        historyLiveStatus,
        hideHistory,
        isLoadingForCurrentUrl,
        playPath,
        onLoadFile,
        onPlayHistory,
        onPlayNetwork,
        onUpdateUrl,
        onSourceLoadState,
        onPlaybackLoadStarted,
        onPlaybackLoadPrepared,
        onPlaybackLoadCancelled,
        acceptPlaybackEvent,
        onRetryFailedLoad,
        updateLivePlaybackForDuration,
        resolveMediaTitle,
        onStopPlayback,
        requestOpenFilePicker,
        openSelectedPaths: openWithSelected,
        playbackTitleMode,
        compactModeEnabled,
        wallpaperModeEnabled,
        subtitlesDisabled,
    };
};
