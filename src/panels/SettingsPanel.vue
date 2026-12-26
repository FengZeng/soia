<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref, watch } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { useCastReceiverSettings } from "../composables/useCastReceiverSettings";
import { useSettingsPanel } from "../composables/useSettingsPanel";
import {
    useRemoteControlQrDialog,
    type RemoteControlStatus,
} from "../composables/useRemoteControlQrDialog";
import RemoteControlQrDialog from "../components/RemoteControlQrDialog.vue";
import ResolverSettings from "../components/ResolverSettings.vue";
import { useResolverSettings } from "../composables/useResolverSettings";
import CustomSelect from "../components/CustomSelect.vue";
import { AUDIO_GROUP_TITLE } from "../composables/settings-sections";
import { getPathDisplayName } from "../utils/getPathDisplayName";
import {
    ENABLE_COMPACT_MODE_SETTING_LABEL,
    LANGUAGE_SETTING_LABEL,
    ONLINE_SUBTITLES_SETTING_GROUP_TITLE,
    OPENSUBTITLES_API_KEY_SETTING_LABEL,
    OPENSUBTITLES_ENABLED_SETTING_LABEL,
    OPENSUBTITLES_LANGUAGES_SETTING_LABEL,
    SUBSOURCE_API_KEY_SETTING_LABEL,
    SUBSOURCE_ENABLED_SETTING_LABEL,
    SUBSOURCE_LANGUAGES_SETTING_LABEL,
    WALLPAPER_MODE_SETTING_LABEL,
    YOUTUBE_DOWNLOAD_DIR_SETTING_LABEL,
    YTDL_PATH_SETTING_LABEL,
    YTDL_COOKIES_FROM_BROWSER_SETTING_LABEL,
    type SettingItem,
    type SettingGroup,
} from "../mock/settings";
import {
    normalizeSettingsLocale,
    setSettingsLocale,
    translateSettingItemLabel,
    translateSettingOption,
    translateSettingsText,
    type SettingsLocale,
} from "../i18n";

const isMobilePlatform =
    typeof navigator !== "undefined" && /Android|iPhone|iPad|iPod/i.test(navigator.userAgent);

const {
    settingGroups,
    runtimeVersions,
    shouldShowSetDefaultMediaButton,
    isSetDefaultButtonDisabled,
    isSetDefaultButtonLoading,
    setDefaultButtonText,
    isSetDefaultSuccess,
    shouldShowUpdateButton,
    isUpdateButtonDisabled,
    updateButtonText,
    isUpdateRetry,
    shouldShowUpdateStatus,
    updateStatusText,
    shouldShowUpdateHint,
    updateHintText,
    openProjectGithub,
    isApplyingMediaAssociation,
    setMediaAssociationToSoia,
    installUpdate,
    resetAllSettings,
    factoryReset,
    isFactoryResetInProgress,
    clearDownloadedSubtitles,
    isClearingOnlineSubtitleCache,
    onlineSubtitleCacheStatus,
    browseForPath,
    setDownloadFolder,
    browseForCustomShaders,
    selectedShaderFiles,
    activeShaderFiles,
    unavailableShaderFiles,
    multiShaderEnabled,
    renderingMode,
    setShaderEnabled,
    setMultiShaderEnabled,
    setRenderingMode,
    removeShaderFromList,
    clearShaders,
    isFixedLogPathItem,
    audioOutputStatus,
    audioOutputError,
    retryAudioOutput,
    isLoading,
} = useSettingsPanel(isMobilePlatform);

const languageSetting = computed(() =>
    settingGroups.value
        .flatMap((group) => group.items)
        .find((item) => item.label === LANGUAGE_SETTING_LABEL),
);
const settingsLocale = computed<SettingsLocale>(() =>
    normalizeSettingsLocale(languageSetting.value?.value),
);
const tr = (text: string | undefined | null): string =>
    translateSettingsText(settingsLocale.value, text);
const itemLabel = (item: SettingItem): string =>
    translateSettingItemLabel(settingsLocale.value, item);
const itemPlaceholder = (item: SettingItem): string | undefined =>
    "placeholder" in item && item.placeholder
        ? tr(item.placeholder)
        : undefined;
const itemBrowseTitle = (item: SettingItem): string =>
    tr("browseTitle" in item ? item.browseTitle ?? "Browse" : "Browse");
const itemOptions = (item: Extract<SettingItem, { type: "select" }>) =>
    item.options.map((option) => ({
        value: option,
        label: translateSettingOption(settingsLocale.value, option),
    }));

const literalInputAttributes = {
    autocapitalize: "none",
    autocorrect: "off",
    spellcheck: "false",
};

const isSubtitleApiKey = (item: SettingItem): boolean =>
    item.label === OPENSUBTITLES_API_KEY_SETTING_LABEL ||
    item.label === SUBSOURCE_API_KEY_SETTING_LABEL;

const onNumberSettingChange = (
    item: Extract<SettingItem, { type: "number" }>,
    event: Event,
) => {
    const input = event.target as HTMLInputElement;
    const value = Number(input.value.trim());
    if (Number.isSafeInteger(value) && value >= item.min) {
        item.value = String(value);
    }
    input.value = item.value;
};

watch(
    settingsLocale,
    (locale) => {
        setSettingsLocale(locale);
        if (typeof document !== "undefined") {
            document.documentElement.lang = locale;
        }
    },
    { immediate: true },
);

const audioStatusText = computed(() => {
    const status = audioOutputStatus.value;
    if (status.passthroughActive) {
        return status.inputCodec
            ? `${status.inputCodec.toUpperCase()} passthrough active`
            : "Passthrough active";
    }
    if (status.outputIssue === "device_disconnected") {
        return "Selected output unavailable";
    }
    if (status.outputIssue === "passthrough_open_failed") {
        return "Passthrough unavailable";
    }
    if (status.outputIssue === "output_unavailable") {
        return "Audio output unavailable";
    }
    return "";
});

const shouldShowAudioRetry = computed(
    () =>
        Boolean(audioOutputError.value) ||
        (audioOutputStatus.value.activeMode === "null_output" &&
            Boolean(audioOutputStatus.value.inputCodec)),
);

const isLinuxPlatform =
    typeof navigator !== "undefined" && /\blinux\b/i.test(navigator.userAgent);
const isWindowsPlatform =
    typeof navigator !== "undefined" && /\bwindows\b/i.test(navigator.userAgent);

const ytdlPathItem = computed(() => {
    const item = settingGroups.value.flatMap(group => group.items)
        .find(item => item.label === YTDL_PATH_SETTING_LABEL);
    return item?.type === "path" ? item : undefined;
});
const resolver = reactive(useResolverSettings(isMobilePlatform, () => settingsLocale.value, ytdlPathItem));
const resetSettings = () => {
    resetAllSettings();
    void resolver.reset();
};

const shouldShowSettingItem = (item: SettingItem): boolean =>
    !(
        (isLinuxPlatform && item.label === ENABLE_COMPACT_MODE_SETTING_LABEL) ||
        (isMobilePlatform && item.label === YOUTUBE_DOWNLOAD_DIR_SETTING_LABEL) ||
        ((isMobilePlatform || resolver.active)
            && item.label === YTDL_COOKIES_FROM_BROWSER_SETTING_LABEL) ||
        (!isWindowsPlatform && item.label === WALLPAPER_MODE_SETTING_LABEL)
    );

const visibleItems = (group: SettingGroup): SettingItem[] =>
    group.items.filter(shouldShowSettingItem);

const onlineSubtitleTabs = [
    {
        id: "opensubtitles",
        label: "OpenSubtitles",
        itemLabels: [
            OPENSUBTITLES_ENABLED_SETTING_LABEL,
            OPENSUBTITLES_API_KEY_SETTING_LABEL,
            OPENSUBTITLES_LANGUAGES_SETTING_LABEL,
        ],
    },
    {
        id: "subsource",
        label: "SubSource",
        itemLabels: [
            SUBSOURCE_ENABLED_SETTING_LABEL,
            SUBSOURCE_API_KEY_SETTING_LABEL,
            SUBSOURCE_LANGUAGES_SETTING_LABEL,
        ],
    },
] as const;
const activeOnlineSubtitleTab = ref<(typeof onlineSubtitleTabs)[number]["id"]>(
    "opensubtitles",
);

const receiver = reactive(useCastReceiverSettings());
const remoteControlError = ref("");
const isLoadingRemoteControl = ref(false);
const remoteControlStatus = ref<RemoteControlStatus | null>(null);
const {
    remoteControlInfo,
    isRemoteQrOpen,
    remoteQrSecondsRemaining,
    showRemoteControlQr,
    closeRemoteQrDialog,
} = useRemoteControlQrDialog((status) => {
    remoteControlStatus.value = status;
});

const showRemoteControl = async () => {
    isLoadingRemoteControl.value = true;
    remoteControlError.value = "";
    try {
        await showRemoteControlQr();
    } catch (error) {
        remoteControlError.value = String(error);
    } finally {
        isLoadingRemoteControl.value = false;
    }
};

const refreshRemoteControlStatus = async () => {
    remoteControlStatus.value = await invoke<RemoteControlStatus>("get_remote_control_status");
};

const setRemoteControlEnabled = async (enabled: boolean) => {
    isLoadingRemoteControl.value = true;
    try {
        remoteControlStatus.value = await invoke<RemoteControlStatus>("set_remote_control_enabled", { enabled });
        closeRemoteQrDialog();
    } catch (error) {
        remoteControlError.value = String(error);
    } finally {
        isLoadingRemoteControl.value = false;
    }
};

const onRemoteControlToggle = (event: Event) => {
    void setRemoteControlEnabled((event.target as HTMLInputElement).checked);
};

const disconnectRemoteControlDevices = async () => {
    try {
        remoteControlStatus.value = await invoke<RemoteControlStatus>("disconnect_remote_control_devices");
    } catch (error) {
        remoteControlError.value = String(error);
    }
};

const onRemoteQrKeydown = (event: KeyboardEvent) => {
    if (event.key === "Escape" && isRemoteQrOpen.value) {
        closeRemoteQrDialog();
    }
};

const visibleOnlineSubtitleItems = (group: SettingGroup): SettingItem[] => {
    const activeTab =
        onlineSubtitleTabs.find((tab) => tab.id === activeOnlineSubtitleTab.value) ??
        onlineSubtitleTabs[0];
    const labels = new Set<string>(activeTab.itemLabels);
    return visibleItems(group).filter((item) => labels.has(item.label));
};

const displayedGroupItems = (group: SettingGroup): SettingItem[] =>
    group.title === ONLINE_SUBTITLES_SETTING_GROUP_TITLE
        ? visibleOnlineSubtitleItems(group)
        : visibleItems(group);

const shouldShowGroup = (group: SettingGroup): boolean =>
    displayedGroupItems(group).length > 0;

const getShaderDisplayName = (path: string): string => {
    const name = getPathDisplayName(path, path);
    return name.replace(/\.glsl$/i, "");
};

const isShaderUnavailable = (path: string): boolean =>
    unavailableShaderFiles.value.includes(path);

const getActiveShaderOrder = (path: string): number | null => {
    const index = activeShaderFiles.value.indexOf(path);
    return index >= 0 ? index + 1 : null;
};

const toggleShaderEnabled = (path: string) => {
    const nextEnabled = !activeShaderFiles.value.includes(path);
    setShaderEnabled(path, nextEnabled);
};

const SHADER_COLLAPSED_VISIBLE_COUNT = 4;
const isShaderListExpanded = ref(false);

const shouldShowShaderListCollapseToggle = computed(
    () => selectedShaderFiles.value.length > SHADER_COLLAPSED_VISIBLE_COUNT,
);
const shouldShowMultiShaderToggle = computed(
    () => selectedShaderFiles.value.length > 1,
);
const visibleShaderFiles = computed(() => {
    if (
        shouldShowShaderListCollapseToggle.value &&
        !isShaderListExpanded.value
    ) {
        return selectedShaderFiles.value.slice(0, SHADER_COLLAPSED_VISIBLE_COUNT);
    }
    return selectedShaderFiles.value;
});

const isNormalRenderingMode = computed(() => renderingMode.value === "normal");
const isAnimeModeRenderingMode = computed(
    () => renderingMode.value === "animeMode",
);
const hasEnabledShaderInCurrentMode = computed(
    () => activeShaderFiles.value.length > 0,
);
const shaderModeHintText = computed(() =>
    isAnimeModeRenderingMode.value
        ? tr("Anime Mode: Auto-detect anime videos and apply shaders only for anime.")
        : tr("General Mode: Selected shaders will be applied to all videos."),
);

watch(
    selectedShaderFiles,
    (next) => {
        if (!next.length) {
            isShaderListExpanded.value = false;
        }
    },
    { deep: true },
);

onMounted(() => {
    void refreshRemoteControlStatus().catch((error: unknown) => { remoteControlError.value = String(error); });
    window.addEventListener("keydown", onRemoteQrKeydown);
});

onBeforeUnmount(() => {
    window.removeEventListener("keydown", onRemoteQrKeydown);
    closeRemoteQrDialog();
});
</script>

<template>
    <div class="panel panel--settings" :inert="isFactoryResetInProgress">
        <div class="panel__header">
            <div class="panel__title">{{ tr("Settings") }}</div>
            <div class="panel__header-actions">
                <div v-if="shouldShowUpdateStatus" class="panel__update-status" aria-live="polite">
                    <span class="panel__spinner" aria-hidden="true"></span>
                    <div class="panel__update-status-text">{{ tr(updateStatusText) }}</div>
                </div>
                <div v-if="shouldShowUpdateButton" class="panel__update-action-wrap">
                    <span
                        v-if="shouldShowUpdateHint"
                        class="panel__update-hint"
                    >
                        {{ tr(updateHintText) }}
                    </span>
                    <button
                        class="panel__action panel__action--glow panel__header-action panel__header-action--compact"
                        type="button"
                        :disabled="isUpdateButtonDisabled"
                        @click="installUpdate"
                    >
                        <span
                            v-if="isUpdateRetry"
                            class="panel__status-icon panel__status-icon--failed"
                            aria-hidden="true"
                        >
                            <svg class="panel__status-icon-svg" viewBox="0 0 20 20">
                                <path d="M5.5 5.5l9 9M14.5 5.5l-9 9" />
                            </svg>
                        </span>
                        <span>{{ tr(updateButtonText) }}</span>
                    </button>
                </div>
                <button
                    v-if="shouldShowSetDefaultMediaButton"
                    class="panel__action panel__action--glow panel__header-action"
                    type="button"
                    :disabled="isSetDefaultButtonDisabled || isApplyingMediaAssociation"
                    @click="setMediaAssociationToSoia"
                >
                    <span
                        v-if="isSetDefaultSuccess"
                        class="panel__status-icon panel__status-icon--success"
                        aria-hidden="true"
                    >
                        <svg class="panel__status-icon-svg" viewBox="0 0 20 20">
                            <path d="M4.5 10.5l3.4 3.4 7.6-7.8" />
                        </svg>
                    </span>
                    <span>{{ tr(setDefaultButtonText) }}</span>
                    <span v-if="isSetDefaultButtonLoading" class="panel__loading-dots" aria-hidden="true">
                        <span class="panel__loading-dot"></span>
                        <span class="panel__loading-dot"></span>
                        <span class="panel__loading-dot"></span>
                    </span>
                </button>
                <button class="panel__reset" type="button" :disabled="isLoading" @click="resetSettings">
                    {{ tr("Reset") }}
                </button>
            </div>
        </div>
        <section
            v-if="remoteControlStatus || remoteControlError"
            class="panel__section panel__remote-control"
        >
            <div class="panel__remote-shell" :class="{ 'panel__remote-shell--disabled': remoteControlStatus && !remoteControlStatus.enabled }">
                <div class="panel__remote-header">
                    <div class="panel__remote-heading">
                        <span class="panel__remote-icon" aria-hidden="true">
                            <svg viewBox="0 0 24 24" fill="none">
                                <rect x="6.5" y="2.5" width="11" height="19" rx="2.5" />
                                <path d="M10 5.5h4M10.5 18.5h3" />
                            </svg>
                        </span>
                        <span class="panel__remote-heading-text">
                            <span class="panel__remote-title">{{ tr("Remote Controller") }}</span>
                            <span class="panel__remote-copy">{{ tr("Control playback from a web browser on the same local network") }}</span>
                        </span>
                    </div>
                    <label class="panel__toggle panel__remote-toggle">
                        <input
                            class="panel__toggle-input"
                            type="checkbox"
                            :checked="remoteControlStatus?.enabled === true"
                            :disabled="isLoadingRemoteControl || !remoteControlStatus"
                            :aria-label="tr('Enable Remote Controller')"
                            @change="onRemoteControlToggle"
                        />
                        <span class="panel__toggle-track"><span class="panel__toggle-thumb"></span></span>
                    </label>
                </div>

                <div v-if="remoteControlStatus?.enabled" class="panel__remote-toolbar">
                    <div class="panel__remote-state">
                        <span class="panel__remote-state-dot" :class="{ 'panel__remote-state-dot--online': remoteControlStatus?.enabled }"></span>
                        <span>{{ tr(remoteControlStatus?.enabled ? "Available on local network" : "Remote access is off") }}</span>
                        <span v-if="remoteControlStatus?.connectedDevices" class="panel__remote-device-count">
                            {{ remoteControlStatus.connectedDevices }} {{ tr("paired") }}
                        </span>
                    </div>
                    <div class="panel__remote-actions">
                        <button
                            v-if="remoteControlStatus?.connectedDevices"
                            class="panel__action panel__action--ghost panel__action--compact"
                            type="button"
                            @click="disconnectRemoteControlDevices"
                        >
                            {{ tr("Disconnect all") }}
                        </button>
                        <button
                            class="panel__action panel__action--accent panel__remote-pair-button"
                            type="button"
                            :disabled="isLoadingRemoteControl || !remoteControlStatus?.enabled"
                            @click="showRemoteControl"
                        >
                            {{ isLoadingRemoteControl ? tr("Preparing…") : tr("Show QR Code") }}
                        </button>
                    </div>
                </div>

                <p v-if="remoteControlError" class="panel__remote-error">{{ remoteControlError }}</p>
            </div>
        </section>
        <section class="panel__section panel__remote-control">
            <div class="panel__remote-shell" :class="{ 'panel__remote-shell--disabled': receiver.status && !receiver.enabled }">
                <div class="panel__remote-header panel__receiver-header" data-window-no-drag>
                    <div class="panel__remote-heading">
                        <span class="panel__remote-icon" aria-hidden="true">
                            <svg viewBox="0 0 24 24" fill="none" stroke-linejoin="round">
                                <path d="M3 9V5a1 1 0 0 1 1-1h16a1 1 0 0 1 1 1v13a1 1 0 0 1-1 1h-7" />
                                <path d="M3 12a7 7 0 0 1 7 7M3 16a3 3 0 0 1 3 3M3 19h.01" />
                            </svg>
                        </span>
                        <span class="panel__remote-heading-text">
                            <span class="panel__remote-title">{{ tr("DLNA Receiver") }}</span>
                            <span class="panel__remote-copy" id="receiver-description">
                                {{ tr("Allow devices on the same local network to cast to this device") }}
                            </span>
                        </span>
                    </div>
                    <label class="panel__toggle panel__remote-toggle">
                        <input
                            class="panel__toggle-input"
                            type="checkbox"
                            role="switch"
                            :aria-label="tr('DLNA Receiver')"
                            aria-describedby="receiver-description"
                            :checked="receiver.enabled"
                            :disabled="!receiver.status || receiver.toggling"
                            @change="receiver.setEnabled(($event.target as HTMLInputElement).checked)"
                            @keydown.enter.prevent="receiver.setEnabled(!receiver.enabled)"
                        />
                        <span class="panel__toggle-track"><span class="panel__toggle-thumb"></span></span>
                    </label>
                </div>
                <div
                    v-if="receiver.status && (receiver.enabled || receiver.saving)"
                    class="panel__remote-toolbar panel__receiver-name"
                    data-window-no-drag
                    @keydown.stop
                >
                    <div class="panel__remote-state" role="status">
                        <span
                            v-if="receiver.hint"
                            class="panel__remote-state-dot"
                            :class="{ 'panel__remote-state-dot--online': receiver.online }"
                        ></span>
                        <span>{{ tr(receiver.hint) }}</span>
                    </div>
                    <input
                        id="receiver-name"
                        type="text"
                        class="panel__input"
                        :class="{ 'panel__input--invalid': receiver.nameInvalid }"
                        :value="receiver.deviceName"
                        :disabled="receiver.saving"
                        :aria-label="tr('Receiver name')"
                        :aria-invalid="receiver.nameInvalid"
                        :aria-describedby="receiver.nameInvalid
                            ? 'receiver-name-error'
                            : receiver.nameError ? 'receiver-save-error' : undefined"
                        autocomplete="off"
                        spellcheck="false"
                        enterkeyhint="done"
                        dir="auto"
                        @input="receiver.editName(($event.target as HTMLInputElement).value)"
                        @blur="receiver.saveName"
                        @keydown.enter="!$event.isComposing && ($event.target as HTMLInputElement).blur()"
                        @keydown.esc="!$event.isComposing && receiver.editName(null)"
                    />
                    <span v-if="receiver.nameInvalid" id="receiver-name-error" role="alert">
                        {{ tr("Enter a name with 1–64 printable characters.") }}
                    </span>
                </div>
                <div v-if="receiver.nameError" id="receiver-save-error" class="panel__remote-error" role="alert">
                    {{ tr(receiver.nameError) }}
                    <span v-if="receiver.online">
                        {{ tr("Discoverable as") }} <bdi>{{ receiver.status?.deviceName }}</bdi>
                    </span>
                </div>
                <div v-if="receiver.error" class="panel__remote-error" role="alert">
                    {{ tr(receiver.error) }}
                    <button
                        v-if="!receiver.status"
                        class="panel__action panel__action--ghost panel__action--compact"
                        type="button"
                        @click="receiver.load"
                    >{{ tr("Retry") }}</button>
                </div>
            </div>
        </section>
        <RemoteControlQrDialog
            :open="isRemoteQrOpen"
            :info="remoteControlInfo"
            :seconds-remaining="remoteQrSecondsRemaining"
            :locale="settingsLocale"
            @close="closeRemoteQrDialog"
        />
        <div v-if="isLoading" class="panel__skeleton">
            <div class="panel__skeleton-row"></div>
            <div class="panel__skeleton-row"></div>
            <div class="panel__skeleton-row"></div>
        </div>
        <div v-else-if="!settingGroups.length" class="panel__empty">
            <div class="panel__empty-title">{{ tr("No settings yet") }}</div>
            <div class="panel__empty-body">
                {{ tr("Add configuration options to start customizing playback.") }}
            </div>
        </div>
        <div v-else class="panel__stack">
            <div
                v-for="group in settingGroups"
                :key="group.title"
                class="panel__section"
                v-show="shouldShowGroup(group)"
            >
                <div class="panel__subtitle panel__subtitle--large">
                    {{ tr(group.title) }}
                </div>
                <div
                    v-if="group.title === ONLINE_SUBTITLES_SETTING_GROUP_TITLE"
                    class="panel__section-toolbar"
                >
                    <div
                        class="panel__tabs"
                        role="tablist"
                        :aria-label="tr('Online subtitle providers')"
                    >
                        <button
                            v-for="tab in onlineSubtitleTabs"
                            :key="tab.id"
                            class="panel__tab"
                            :class="{
                                'panel__tab--active': activeOnlineSubtitleTab === tab.id,
                            }"
                            type="button"
                            role="tab"
                            :aria-selected="activeOnlineSubtitleTab === tab.id"
                            @click="activeOnlineSubtitleTab = tab.id"
                        >
                            {{ tab.label }}
                        </button>
                    </div>
                    <div class="panel__toolbar-actions">
                        <div
                            v-if="onlineSubtitleCacheStatus"
                            class="panel__cache-status"
                            role="status"
                        >
                            {{ tr(onlineSubtitleCacheStatus) }}
                        </div>
                        <button
                            class="panel__action panel__action--ghost panel__action--compact"
                            type="button"
                            :disabled="isClearingOnlineSubtitleCache"
                            @click="clearDownloadedSubtitles"
                        >
                            {{ isClearingOnlineSubtitleCache ? tr("Clearing...") : tr("Clear Cache") }}
                        </button>
                    </div>
                </div>
                <div class="panel__table panel__table--card">
                    <div
                        v-for="item in displayedGroupItems(group)"
                        :key="item.label"
                        class="panel__row panel__row--card"
                        :class="{ 'panel__row--ytdl': item.label === YTDL_PATH_SETTING_LABEL }"
                    >
                        <div class="panel__card-text">
                            <div class="panel__card-title">
                                {{ itemLabel(item) }}
                            </div>
                            <div
                                v-if="item.label === YOUTUBE_DOWNLOAD_DIR_SETTING_LABEL"
                                class="panel__card-subtitle"
                            >
                                {{ tr("Each playlist gets its own subfolder.") }}
                            </div>
                        </div>
                        <div class="panel__control panel__control--card">
                            <template v-if="item.type === 'path'">
                                <div class="panel__path-field">
                                    <div class="panel__path-control">
                                        <template v-if="isFixedLogPathItem(item)">
                                            <span class="panel__value-text panel__path-text panel__path-text--log">
                                                {{ item.value || itemPlaceholder(item) || tr("Unavailable") }}
                                            </span>
                                        </template>
                                        <template v-else-if="item.label === YOUTUBE_DOWNLOAD_DIR_SETTING_LABEL">
                                            <span
                                                class="panel__value-text panel__path-text"
                                                :title="item.value || itemPlaceholder(item)"
                                            >
                                                {{ item.value || itemPlaceholder(item) }}
                                            </span>
                                            <button
                                                v-if="item.value"
                                                class="panel__action panel__action--ghost panel__action--compact"
                                                type="button"
                                                :title="tr('Use the system Downloads folder')"
                                                :aria-label="tr('Use the system Downloads folder')"
                                                @click="setDownloadFolder(item, '')"
                                            >
                                                {{ tr("Reset") }}
                                            </button>
                                        </template>
                                        <ResolverSettings
                                            v-else-if="item.label === YTDL_PATH_SETTING_LABEL"
                                            :resolver="resolver"
                                            :label="itemLabel(item)"
                                            :invalid="Boolean(item.validationMessage && !resolver.active)"
                                        />
                                        <template v-else>
                                            <input
                                                v-model="item.value"
                                                class="panel__input panel__input--path"
                                                :class="{ 'panel__input--invalid': item.validationMessage }"
                                                type="text"
                                                v-bind="literalInputAttributes"
                                                :placeholder="itemPlaceholder(item)"
                                                :aria-invalid="Boolean(item.validationMessage)"
                                            />
                                        </template>
                                        <button
                                            v-if="item.label !== YTDL_PATH_SETTING_LABEL || !isMobilePlatform"
                                            class="panel__action panel__action--ghost panel__action--icon panel__path-action"
                                            type="button"
                                            :disabled="item.label === YTDL_PATH_SETTING_LABEL && resolver.busy"
                                            :title="isFixedLogPathItem(item) ? tr('Open Folder') : itemBrowseTitle(item)"
                                            :aria-label="isFixedLogPathItem(item) ? tr('Open Folder') : itemBrowseTitle(item)"
                                            @click="browseForPath(item, item.label === YTDL_PATH_SETTING_LABEL ? resolver.useLocal : undefined)"
                                        >
                                            <svg
                                                class="panel__action-icon panel__path-action-icon"
                                                xmlns="http://www.w3.org/2000/svg"
                                                viewBox="0 0 24 24"
                                                fill="none"
                                                stroke="currentColor"
                                                stroke-width="2"
                                                stroke-linecap="round"
                                                stroke-linejoin="round"
                                            >
                                                <path
                                                    d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"
                                                ></path>
                                            </svg>
                                        </button>
                                    </div>
                                    <p
                                        v-if="item.validationMessage && !(item.label === YTDL_PATH_SETTING_LABEL && (resolver.active || resolver.editingServer))"
                                        class="panel__validation"
                                        role="status"
                                    >
                                        <svg
                                            class="panel__validation-icon"
                                            xmlns="http://www.w3.org/2000/svg"
                                            viewBox="0 0 24 24"
                                            fill="none"
                                            stroke="currentColor"
                                            stroke-width="2"
                                            stroke-linecap="round"
                                            stroke-linejoin="round"
                                            aria-hidden="true"
                                        >
                                            <path d="M10.3 3.9 1.8 18a2 2 0 0 0 1.7 3h17a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0Z" />
                                            <path d="M12 9v4" />
                                            <path d="M12 17h.01" />
                                        </svg>
                                        <span>{{ tr(item.validationMessage) }}</span>
                                    </p>
                                </div>
                            </template>
                            <template v-else-if="item.type === 'text'">
                                <div class="panel__path-field">
                                    <input
                                        v-model="item.value"
                                        class="panel__input panel__input--path"
                                        :class="{ 'panel__input--invalid': item.validationMessage }"
                                        type="text"
                                        v-bind="isSubtitleApiKey(item) ? literalInputAttributes : undefined"
                                        :placeholder="itemPlaceholder(item)"
                                        :aria-invalid="Boolean(item.validationMessage)"
                                    />
                                    <p
                                        v-if="item.validationMessage"
                                        class="panel__validation"
                                        role="status"
                                    >
                                        <svg
                                            class="panel__validation-icon"
                                            xmlns="http://www.w3.org/2000/svg"
                                            viewBox="0 0 24 24"
                                            fill="none"
                                            stroke="currentColor"
                                            stroke-width="2"
                                            stroke-linecap="round"
                                            stroke-linejoin="round"
                                            aria-hidden="true"
                                        >
                                            <path d="M10.3 3.9 1.8 18a2 2 0 0 0 1.7 3h17a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0Z" />
                                            <path d="M12 9v4" />
                                            <path d="M12 17h.01" />
                                        </svg>
                                        <span>{{ tr(item.validationMessage) }}</span>
                                    </p>
                                </div>
                            </template>
                            <template v-else-if="item.type === 'number'">
                                <div class="panel__number-field">
                                    <input
                                        :value="item.value"
                                        class="panel__input panel__input--inline"
                                        type="text"
                                        inputmode="numeric"
                                        autocomplete="off"
                                        :aria-label="itemLabel(item)"
                                        @change="onNumberSettingChange(item, $event)"
                                        @keydown.enter.prevent="($event.target as HTMLInputElement).blur()"
                                    />
                                    <span class="panel__number-unit">{{ item.unit }}</span>
                                </div>
                            </template>
                            <template v-else-if="item.type === 'slider'">
                                <div class="panel__slider">
                                    <input
                                        v-model="item.value"
                                        class="panel__slider-input"
                                        type="range"
                                        :min="item.min"
                                        :max="item.max"
                                        :step="item.step"
                                        :style="{
                                            '--slider-value': `${
                                                ((Number(item.value) - item.min) /
                                                    (item.max - item.min)) *
                                                100
                                            }%`,
                                        }"
                                    />
                                    <div class="panel__slider-value">
                                        {{ item.value }}{{ item.unit }}
                                    </div>
                                </div>
                            </template>
                            <template v-else-if="item.type === 'toggle'">
                                <label class="panel__toggle">
                                    <input
                                        class="panel__toggle-input"
                                        type="checkbox"
                                        :checked="item.value === item.onValue"
                                        @change="
                                            item.value = ($event.target as HTMLInputElement).checked
                                                ? item.onValue
                                                : item.offValue
                                        "
                                    />
                                    <span class="panel__toggle-track">
                                        <span class="panel__toggle-thumb"></span>
                                    </span>
                                </label>
                            </template>
                            <template v-else>
                                <CustomSelect
                                    v-model="item.value"
                                    :options="itemOptions(item)"
                                    :aria-label="itemLabel(item)"
                                />
                            </template>
                        </div>
                    </div>
                </div>
                <div
                    v-if="
                        group.title === AUDIO_GROUP_TITLE &&
                        (audioStatusText || audioOutputError)
                    "
                    class="panel__audio-status"
                >
                    <span>{{ tr(audioOutputError || audioStatusText) }}</span>
                    <button
                        v-if="shouldShowAudioRetry"
                        class="panel__action panel__action--ghost panel__action--compact"
                        type="button"
                        @click="retryAudioOutput"
                    >
                        {{ tr("Retry") }}
                    </button>
                </div>
                <template v-if="group.title === 'Playback'">
                    <div class="panel__subtitle panel__subtitle--large">
                        {{ tr("Rendering") }}
                    </div>
                    <div class="panel__table panel__table--card">
                        <div class="panel__row panel__row--card panel__row--shader-header">
                            <div class="panel__card-text">
                                <div class="panel__card-title">{{ tr("Custom Shader") }}</div>
                                <div class="panel__card-subtitle">
                                    {{ tr("Select one or more .glsl shader files.") }}
                                </div>
                            </div>
                            <div class="panel__control panel__control--card panel__control--stack">
                                <div class="panel__actions panel__actions--inline panel__actions--shader">
                                    <button
                                        class="panel__action panel__action--ghost panel__action--compact"
                                        type="button"
                                        @click="browseForCustomShaders"
                                    >
                                        {{ tr("Add Shaders") }}
                                    </button>
                                    <button
                                        class="panel__action panel__action--ghost panel__action--compact"
                                        type="button"
                                        :disabled="!selectedShaderFiles.length"
                                        @click="clearShaders"
                                    >
                                        {{ tr("Clear") }}
                                    </button>
                                </div>
                            </div>
                        </div>
                        <div class="panel__row panel__row--card panel__row--stacked">
                            <div class="panel__shader-list-wrap">
                                <div class="panel__shader-mode-hint">
                                    {{ shaderModeHintText }}
                                </div>
                                <div
                                    v-if="!selectedShaderFiles.length"
                                    class="panel__shader-empty"
                                >
                                    {{ tr("No shader files selected.") }}
                                </div>
                                <div v-else class="panel__shader-list">
                                    <div
                                        v-for="shaderPath in visibleShaderFiles"
                                        :key="shaderPath"
                                        class="panel__shader-item"
                                        :class="{
                                            'panel__shader-item--active':
                                                getActiveShaderOrder(shaderPath) !== null,
                                            'panel__shader-item--unavailable':
                                                isShaderUnavailable(shaderPath),
                                        }"
                                        role="checkbox"
                                        :aria-checked="
                                            getActiveShaderOrder(shaderPath) !== null
                                        "
                                        :aria-disabled="
                                            isShaderUnavailable(shaderPath)
                                        "
                                        :tabindex="
                                            isShaderUnavailable(shaderPath) ? -1 : 0
                                        "
                                        :title="
                                            isShaderUnavailable(shaderPath)
                                                ? tr(`File not found: ${shaderPath}`)
                                                : shaderPath
                                        "
                                        @click="toggleShaderEnabled(shaderPath)"
                                        @keydown.enter.prevent="
                                            toggleShaderEnabled(shaderPath)
                                        "
                                        @keydown.space.prevent="
                                            toggleShaderEnabled(shaderPath)
                                        "
                                    >
                                        <span
                                            v-if="multiShaderEnabled"
                                            class="panel__shader-select"
                                            :class="{
                                                'panel__shader-select--active':
                                                    getActiveShaderOrder(shaderPath) !== null,
                                                'panel__shader-select--unavailable':
                                                    isShaderUnavailable(shaderPath),
                                            }"
                                            :title="
                                                getActiveShaderOrder(shaderPath) !== null
                                                    ? tr(`Shader order ${getActiveShaderOrder(shaderPath)}`)
                                                    : tr('Select shader')
                                            "
                                        >
                                            {{ getActiveShaderOrder(shaderPath) ?? "" }}
                                        </span>
                                        <span class="panel__shader-name">
                                            {{ getShaderDisplayName(shaderPath) }}
                                        </span>
                                        <span
                                            v-if="isShaderUnavailable(shaderPath)"
                                            class="panel__shader-missing"
                                        >
                                            {{ tr("Missing") }}
                                        </span>
                                        <button
                                            class="panel__shader-remove"
                                            type="button"
                                            :aria-label="tr('Remove shader')"
                                            @click.stop.prevent="
                                                removeShaderFromList(shaderPath)
                                            "
                                        >
                                            <svg
                                                class="panel__shader-remove-icon"
                                                viewBox="0 0 24 24"
                                                fill="none"
                                                stroke="currentColor"
                                                stroke-width="2"
                                                stroke-linecap="round"
                                            >
                                                <path d="M6 6l12 12M18 6l-12 12" />
                                            </svg>
                                        </button>
                                    </div>
                                </div>
                                <div class="panel__shader-list-footer">
                                    <div class="panel__shader-list-footer-left">
                                        <label
                                            v-if="shouldShowMultiShaderToggle"
                                            class="panel__shader-multi-toggle"
                                        >
                                            <span class="panel__shader-multi-label">
                                                {{ tr("Use Multiple Shader") }}
                                            </span>
                                            <span class="panel__toggle panel__toggle--shader-multi">
                                                <input
                                                    class="panel__toggle-input"
                                                    type="checkbox"
                                                    :checked="multiShaderEnabled"
                                                    @change="
                                                        setMultiShaderEnabled(
                                                            ($event.target as HTMLInputElement).checked,
                                                        )
                                                    "
                                                />
                                                <span class="panel__toggle-track">
                                                    <span class="panel__toggle-thumb"></span>
                                                </span>
                                            </span>
                                        </label>
                                    </div>

                                    <div class="panel__shader-list-footer-center">
                                        <button
                                            class="panel__shader-mode-switch"
                                            type="button"
                                            @click="
                                                setRenderingMode(
                                                    isNormalRenderingMode ? 'animeMode' : 'normal',
                                                )
                                            "
                                        >
                                            <span
                                                class="panel__shader-mode-switch-item"
                                                :class="{
                                                    'panel__shader-mode-switch-item--current':
                                                        isNormalRenderingMode,
                                                    'panel__shader-mode-switch-item--enabled':
                                                        isNormalRenderingMode &&
                                                        hasEnabledShaderInCurrentMode,
                                                }"
                                            >
                                                {{ tr("General Mode") }}
                                            </span>
                                            <span
                                                class="panel__shader-mode-switch-item"
                                                :class="{
                                                    'panel__shader-mode-switch-item--current':
                                                        isAnimeModeRenderingMode,
                                                    'panel__shader-mode-switch-item--enabled':
                                                        isAnimeModeRenderingMode &&
                                                        hasEnabledShaderInCurrentMode,
                                                }"
                                            >
                                                {{ tr("Anime Mode") }}
                                            </span>
                                        </button>
                                    </div>

                                    <div class="panel__shader-list-footer-right">
                                        <div
                                            v-if="shouldShowShaderListCollapseToggle"
                                            class="panel__shader-list-actions"
                                        >
                                            <button
                                                class="panel__action panel__action--ghost panel__action--compact panel__shader-toggle"
                                                type="button"
                                                @click="
                                                    isShaderListExpanded = !isShaderListExpanded
                                                "
                                            >
                                                <span>
                                                    {{
                                                        isShaderListExpanded
                                                            ? tr(`Collapse (${selectedShaderFiles.length})`)
                                                            : tr(`Show all (${selectedShaderFiles.length})`)
                                                    }}
                                                </span>
                                                <svg
                                                    class="panel__shader-toggle-icon"
                                                    viewBox="0 0 20 20"
                                                    fill="none"
                                                    stroke="currentColor"
                                                    stroke-width="2"
                                                    stroke-linecap="round"
                                                    stroke-linejoin="round"
                                                    aria-hidden="true"
                                                >
                                                    <path
                                                        v-if="isShaderListExpanded"
                                                        d="M5 12l5-5 5 5"
                                                    />
                                                    <path
                                                        v-else
                                                        d="M5 8l5 5 5-5"
                                                    />
                                                </svg>
                                            </button>
                                        </div>
                                    </div>
                                </div>
                            </div>
                        </div>
                    </div>
                </template>
            </div>
            <div class="panel__section">
                <div class="panel__subtitle panel__subtitle--large">
                    {{ tr("About") }}
                </div>
                <div class="panel__table panel__table--card">
                    <div class="panel__row panel__row--card" data-window-no-drag>
                        <div class="panel__card-text">
                            <div class="panel__card-title">{{ tr("GitHub") }}</div>
                        </div>
                        <div class="panel__control panel__control--card">
                            <div class="panel__social-actions">
                                <a
                                    class="panel__link-button"
                                    href="https://github.com/FengZeng/soia"
                                    target="_blank"
                                    rel="noopener noreferrer"
                                    data-window-no-drag
                                    @click.prevent="openProjectGithub"
                                >
                                    https://github.com/FengZeng/soia
                                </a>
                            </div>
                        </div>
                    </div>
                    <div class="panel__row panel__row--card">
                        <div class="panel__card-text">
                            <div class="panel__card-title">{{ tr("Runtime") }}</div>
                        </div>
                        <div class="panel__control panel__control--card">
                            <span class="panel__value-text">
                                Soia {{ runtimeVersions?.soiaVersion ?? tr("Unavailable") }}
                                · mpv {{ runtimeVersions?.mpvVersion ?? tr("Unavailable") }}
                                · FFmpeg {{ runtimeVersions?.ffmpegVersion ?? tr("Unavailable") }}
                            </span>
                        </div>
                    </div>
                    <div class="panel__row panel__row--card">
                        <div class="panel__card-text">
                            <div class="panel__card-title">{{ tr("Clear All Local Data") }}</div>
                        </div>
                        <div class="panel__control panel__control--card">
                            <button
                                class="panel__reset panel__reset--danger"
                                type="button"
                                :disabled="isLoading || isFactoryResetInProgress"
                                @click="factoryReset"
                            >
                                {{
                                    isFactoryResetInProgress
                                        ? tr("Resetting...")
                                        : tr("Factory Reset")
                                }}
                            </button>
                        </div>
                    </div>
                </div>
            </div>
        </div>
    </div>
</template>

<style scoped src="../styles/panels.css"></style>
