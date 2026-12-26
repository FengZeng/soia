import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import { confirm, message } from "@tauri-apps/plugin-dialog";
import { relaunch } from "@tauri-apps/plugin-process";
import { SETTINGS_UPDATED_EVENT } from "../mock/settings";
import {
    createDebouncedUiStateSaver,
    clearOnlineSubtitleCache,
    factoryReset as invokeFactoryReset,
    loadSettingsState,
} from "./useUiStateStore";
import {
    useGeneralSettingsSection,
    type StoredSettingGroup,
    useRenderingSettingsSection,
    type StoredRenderingState,
    useAboutSection,
    useUpdateSection,
    useMediaAssociationSection,
    useAudioSettingsSection,
} from "./settings-sections";
import type { AudioSettings } from "../types/audio";
import {
    getSettingsLocale,
    translateSettingsText,
} from "../i18n";

export const useSettingsPanel = (mobile = false) => {
    const isMacOS =
        typeof navigator !== "undefined" && /mac|darwin/i.test(navigator.userAgent);
    const isWindowsPlatform =
        typeof navigator !== "undefined" && /\bwindows\b/i.test(navigator.userAgent);

    const isLoading = ref(true);
    const isFactoryResetInProgress = ref(false);
    const isClearingOnlineSubtitleCache = ref(false);
    const onlineSubtitleCacheStatus = ref("");
    const uiStateSaver = createDebouncedUiStateSaver(300);
    let disposed = false;

    const general = useGeneralSettingsSection(isWindowsPlatform);
    const rendering = useRenderingSettingsSection();
    const about = useAboutSection();
    const update = useUpdateSection();
    const mediaAssociation = useMediaAssociationSection(isMacOS);
    const audio = useAudioSettingsSection();
    const settingGroups = computed(() => {
        const groups = [...general.settingGroups.value];
        const playbackIndex = groups.findIndex(
            (group) => group.title === "Playback",
        );
        groups.splice(
            playbackIndex >= 0 ? playbackIndex + 1 : groups.length,
            0,
            audio.settingGroup.value,
        );
        return groups;
    });

    const emitSettingsUpdated = () => {
        if (typeof window === "undefined") return;
        window.dispatchEvent(
            new CustomEvent(SETTINGS_UPDATED_EVENT, {
                detail: {
                    groups: general.toPersistedGroups(),
                    rendering: rendering.toPersistedRendering(),
                    audio: audio.toPersistedAudio(),
                },
            }),
        );
    };

    const buildPersistedState = () => ({
        settings: {
            groups: general.toPersistedGroups(),
        },
        rendering: rendering.toPersistedRendering(),
    });

    const saveStateDebounced = () => {
        uiStateSaver.saveDebounced(buildPersistedState());
    };

    const saveStateImmediately = () => {
        uiStateSaver.flush(buildPersistedState());
    };

    const loadState = async () => {
        const stored = await loadSettingsState<{
            settings?: { groups?: StoredSettingGroup[] };
            rendering?: StoredRenderingState;
            audio?: AudioSettings;
        }>();

        if (disposed) return;
        await general.loadGeneralSettings(stored?.settings?.groups);
        if (disposed) return;
        await rendering.loadRenderingSettings(stored?.rendering);
        if (disposed) return;
        await audio.loadAudioSettings(stored?.audio);
        isLoading.value = false;
    };

    const resetAllSettings = () => {
        general.resetGeneralSettings();
        rendering.resetRenderingSettings();
        audio.resetAudioSettings();
    };

    const factoryReset = async () => {
        if (isLoading.value || isFactoryResetInProgress.value) return;

        const tr = (text: string): string =>
            translateSettingsText(getSettingsLocale(), text);

        const confirmed = await confirm(
            tr("Factory reset will erase local history, playlists, settings, and network records. UUID will be kept. Continue?"),
            {
                title: tr("Factory Reset"),
                kind: "warning",
                okLabel: tr(mobile ? "Reset and Reload" : "Reset and Restart"),
                cancelLabel: tr("Cancel"),
            },
        ).catch(() => false);

        if (!confirmed || disposed || isFactoryResetInProgress.value) return;

        isFactoryResetInProgress.value = true;
        uiStateSaver.cancel();
        let status;
        try {
            status = await invokeFactoryReset();
        } catch {
            isFactoryResetInProgress.value = false;
            await message(tr("Could not complete factory reset."), {
                title: tr("Factory Reset"), kind: "error",
            }).catch(() => {});
            return;
        }

        // Once storage has been reset, this panel must never save its previous snapshot.
        general.dispose(false);
        rendering.dispose();
        if (status === "resolverCleanupIncomplete" || status === "resolverResetFailed") {
            const warning = status === "resolverCleanupIncomplete"
                ? "Resolver settings reset. Some access tokens may remain in system storage."
                : "Other data was reset, but YtResolver settings and access tokens could not be cleared.";
            await message(tr(warning), { title: tr("Factory Reset"), kind: "warning" }).catch(() => {});
        }
        if (!mobile) {
            try {
                await relaunch();
                return;
            } catch {
                await message(tr("Reset complete. Restart Soia manually to apply all changes."), {
                    title: tr("Factory Reset"), kind: "warning",
                }).catch(() => {});
            }
        }

        // Reloading the WebView leaves the native player running. Apply its defaults first.
        audio.resetAudioSettings();
        await Promise.allSettled([
            general.loadGeneralSettings(),
            rendering.loadRenderingSettings(),
            audio.applySectionSideEffects(),
        ]);
        window.location.reload();
    };

    const formatBytes = (bytes: number): string => {
        if (bytes < 1024) return `${bytes} B`;
        if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
        return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
    };

    const clearDownloadedSubtitles = async () => {
        if (isClearingOnlineSubtitleCache.value) return;
        isClearingOnlineSubtitleCache.value = true;
        onlineSubtitleCacheStatus.value = "";
        try {
            const result = await clearOnlineSubtitleCache();
            onlineSubtitleCacheStatus.value =
                result.removedFiles === 0
                    ? "No downloaded subtitles to clear."
                    : `Cleared ${result.removedFiles} file${
                          result.removedFiles === 1 ? "" : "s"
                      } (${formatBytes(result.removedBytes)}).`;
        } catch (error) {
            onlineSubtitleCacheStatus.value = String(error);
        } finally {
            isClearingOnlineSubtitleCache.value = false;
        }
    };

    onMounted(() => {
        void loadState();
        void about.loadRuntimeVersions();
        void mediaAssociation.refreshMediaAssociationStatus();
        void update.loadUpdateAvailability();
        void update.setupUpdateAvailabilityListener();
    });

    onUnmounted(() => {
        disposed = true;
        const flush = !isLoading.value && !isFactoryResetInProgress.value;
        if (flush) saveStateImmediately();
        general.dispose(flush);
        rendering.dispose();
        update.dispose();
    });

    watch(
        general.settingGroups,
        () => {
            if (isLoading.value || isFactoryResetInProgress.value) return;
            general.applySectionSideEffects();
            saveStateDebounced();
            emitSettingsUpdated();
        },
        { deep: true },
    );

    watch(
        audio.settingGroup,
        () => {
            if (isLoading.value || isFactoryResetInProgress.value) return;
            void audio.applySectionSideEffects();
            saveStateImmediately();
            emitSettingsUpdated();
        },
        { deep: true },
    );

    watch(
        [
            rendering.renderingMode,
            rendering.selectedShaderFiles,
            rendering.activeShaderFiles,
        ],
        () => {
            if (isLoading.value || isFactoryResetInProgress.value) return;
            rendering.scheduleApplyRenderingOptions();
            saveStateImmediately();
            emitSettingsUpdated();
        },
        { deep: true },
    );

    return {
        settingGroups,
        audioOutputStatus: audio.outputStatus,
        audioOutputError: audio.outputError,
        retryAudioOutput: audio.retryOutput,
        runtimeVersions: about.runtimeVersions,
        mediaAssociationStatus: mediaAssociation.mediaAssociationStatus,
        canManageMediaAssociation: mediaAssociation.canManageMediaAssociation,
        shouldShowSetDefaultMediaButton:
            mediaAssociation.shouldShowSetDefaultMediaButton,
        isSetDefaultButtonDisabled: mediaAssociation.isSetDefaultButtonDisabled,
        isSetDefaultButtonLoading: mediaAssociation.isSetDefaultButtonLoading,
        setDefaultButtonText: mediaAssociation.setDefaultButtonText,
        isSetDefaultSuccess: mediaAssociation.isSetDefaultSuccess,
        shouldShowUpdateButton: update.shouldShowUpdateButton,
        isUpdateButtonDisabled: update.isUpdateButtonDisabled,
        updateButtonText: update.updateButtonText,
        isUpdateRetry: update.isUpdateRetry,
        shouldShowUpdateStatus: update.shouldShowUpdateStatus,
        updateStatusText: update.updateStatusText,
        shouldShowUpdateHint: update.shouldShowUpdateHint,
        updateHintText: update.updateHintText,
        mediaAssociationSummary: mediaAssociation.mediaAssociationSummary,
        mediaAssociationMessage: mediaAssociation.mediaAssociationMessage,
        isCheckingMediaAssociation: mediaAssociation.isCheckingMediaAssociation,
        isApplyingMediaAssociation: mediaAssociation.isApplyingMediaAssociation,
        refreshMediaAssociationStatus: mediaAssociation.refreshMediaAssociationStatus,
        setMediaAssociationToSoia: mediaAssociation.setMediaAssociationToSoia,
        installUpdate: update.installUpdate,
        openProjectGithub: about.openProjectGithub,
        resetAllSettings,
        factoryReset,
        isFactoryResetInProgress,
        clearDownloadedSubtitles,
        isClearingOnlineSubtitleCache,
        onlineSubtitleCacheStatus,
        browseForPath: general.browseForPath,
        setDownloadFolder: general.setDownloadFolder,
        browseForCustomShaders: rendering.browseForCustomShaders,
        selectedShaderFiles: rendering.selectedShaderFiles,
        activeShaderFiles: rendering.activeShaderFiles,
        unavailableShaderFiles: rendering.unavailableShaderFiles,
        multiShaderEnabled: rendering.multiShaderEnabled,
        renderingMode: rendering.renderingMode,
        setShaderEnabled: rendering.setShaderEnabled,
        setMultiShaderEnabled: rendering.setMultiShaderEnabled,
        setRenderingMode: rendering.setRenderingMode,
        removeShaderFromList: rendering.removeShaderFromList,
        clearShaders: rendering.clearShaders,
        isFixedLogPathItem: general.isFixedLogPathItem,
        isLoading,
    };
};
