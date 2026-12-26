import { isReceiverKey } from "../utils/playbackDisplay";
import type { Ref } from "vue";
import type { ProgressPayload } from "../types/media";
import type { PlaybackLoadingState } from "./usePlaybackLoadingState";

type EndFilePayload = {
    reason?: string;
};

type PendingResume = {
    url: string;
    position: number;
};

type PlayerApi = {
    state: {
        media: {
            url: string;
            title: string;
            isFileLoaded: boolean;
        };
        playback: {
            duration: number;
        };
        window: {
            isFullscreen: boolean;
        };
    };
    setLoopFile: (enabled: boolean) => Promise<void>;
    syncMpvRenderTarget: () => Promise<void>;
};

type HistoryApi = {
    markPlaybackStarted: (
        path: string,
        position: number,
        duration: number,
        title?: string,
        isLivePlayback?: boolean,
    ) => void;
    recordProgress: (
        path: string,
        position: number,
        duration: number,
        isPlaying: boolean,
        title?: string,
        isLivePlayback?: boolean,
    ) => void;
};

type NowPlayingApi = {
    updateNowPlayingMetadata: () => void;
    captureNowPlayingArtwork: () => Promise<void>;
};

type TracksApi = {
    applyExternalTracksForUrl: (url: string, mediaTitle?: string) => Promise<void>;
};

type UseAppPlaybackEventsOptions = {
    player: PlayerApi;
    tracks: TracksApi;
    history: HistoryApi;
    historyLiveStatus: Readonly<Ref<boolean | undefined>>;
    nowPlaying: NowPlayingApi;
    pendingResume: Ref<PendingResume | null>;
    isLoopOne: Ref<boolean>;
    loadingState: PlaybackLoadingState;
};

export const useAppPlaybackEvents = ({
    player,
    tracks,
    history,
    historyLiveStatus,
    nowPlaying,
    pendingResume,
    isLoopOne,
    loadingState,
}: UseAppPlaybackEventsOptions) => {
    const { finishLoading, clearLoadError } = loadingState;
    const onFileLoaded = () => {
        const pending = pendingResume.value;
        const resumePosition =
            pending && pending.url === player.state.media.url
                ? pending.position
                : 0;
        if (pending && pending.url === player.state.media.url) {
            pendingResume.value = null;
        }

        history.markPlaybackStarted(
            player.state.media.url,
            resumePosition,
            player.state.playback.duration,
            player.state.media.title,
            historyLiveStatus.value,
        );
        const receiving = isReceiverKey(player.state.media.url);
        void player.setLoopFile(!receiving && isLoopOne.value);
        finishLoading();
        clearLoadError();
        nowPlaying.updateNowPlayingMetadata();
        if (!receiving) {
            void nowPlaying.captureNowPlayingArtwork();
            void tracks.applyExternalTracksForUrl(
                player.state.media.url,
                player.state.media.title,
            );
        }
        if (player.state.window.isFullscreen) {
            void player.syncMpvRenderTarget();
        }
    };

    const onProgress = (payload: ProgressPayload) => {
        if (!player.state.media.isFileLoaded) return;
        history.recordProgress(
            player.state.media.url,
            payload.time_pos,
            player.state.playback.duration,
            payload.is_playing,
            player.state.media.title,
            historyLiveStatus.value,
        );
    };

    const onEndFile = ({ reason }: EndFilePayload) => {
        // Open errors are handled by the request-scoped sourceLoadError snapshot.
        if (reason !== "eof") return;
        finishLoading();
    };

    const onPlaybackRestart = () => {
        finishLoading();
        clearLoadError();
    };

    return {
        onFileLoaded,
        onPlaybackRestart,
        onProgress,
        onEndFile,
    };
};
