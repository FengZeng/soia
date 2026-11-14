import { ref } from "vue";

export type SourceLoadState = {
    loading: boolean;
    loadingKey: string | null;
    error: string | null;
    revision?: number;
};

const loadErrorMessage = (error: unknown): string => {
    if (typeof error === "string" && error.trim()) return error.trim();
    if (error && typeof error === "object") {
        const clientError = error as { message?: unknown; error?: { message?: unknown } };
        const message = clientError.error?.message ?? clientError.message;
        if (typeof message === "string" && message.trim()) return message.trim();
    }
    return "The media could not be opened. Check the address and try again.";
};

export const usePlaybackLoadingState = () => {
    const isLoading = ref(false);
    const loadingUrl = ref("");
    const loadError = ref("");
    const failedUrl = ref("");
    let lastSourceLoadState: SourceLoadState | null = null;

    const clearLoadError = () => {
        loadError.value = "";
        failedUrl.value = "";
    };

    const beginLoading = (url: string) => {
        lastSourceLoadState = null;
        clearLoadError();
        isLoading.value = true;
        loadingUrl.value = url;
    };

    const finishLoading = () => {
        isLoading.value = false;
        loadingUrl.value = "";
    };

    const failLoading = (url: string, error: unknown) => {
        const message = loadErrorMessage(error);
        // Command rejection and the matching Core snapshot can arrive in either order.
        lastSourceLoadState = { loading: false, loadingKey: url, error: message };
        finishLoading();
        failedUrl.value = url;
        loadError.value = message;
    };

    const applySourceLoadState = (incoming: SourceLoadState, currentUrl: string) => {
        const error = incoming.error?.trim() || null;
        const state = {
            ...incoming,
            loadingKey: incoming.loadingKey || (error ? loadingUrl.value || currentUrl : null),
            error,
        };
        // Progress snapshots retain the last error. Closing its card must keep it closed.
        if (
            lastSourceLoadState?.loading === state.loading &&
            lastSourceLoadState.loadingKey === state.loadingKey &&
            lastSourceLoadState.error === state.error
        ) return false;
        lastSourceLoadState = { ...state };
        if (state.loading) {
            clearLoadError();
            isLoading.value = true;
            loadingUrl.value = state.loadingKey || currentUrl;
            return false;
        }
        if (!state.error) return false;
        if (
            state.loadingKey &&
            state.loadingKey !== loadingUrl.value &&
            state.loadingKey !== currentUrl
        ) return false;
        failLoading(state.loadingKey || loadingUrl.value || currentUrl, state.error);
        return true;
    };

    return {
        isLoading,
        loadingUrl,
        loadError,
        failedUrl,
        clearLoadError,
        beginLoading,
        finishLoading,
        failLoading,
        applySourceLoadState,
    };
};

export type PlaybackLoadingState = ReturnType<typeof usePlaybackLoadingState>;
