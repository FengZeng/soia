<script setup lang="ts">
import { computed, nextTick, reactive, ref, watch } from "vue";
import type { HistoryEntry } from "../types/history";
import type {
    NetworkConnection,
    NetworkFileRow,
    NetworkPlayRequest,
} from "../types/network";
import { normalizePlaybackKey } from "../utils/playbackDisplay";
import {
    resolvePlaybackSource,
    type ResolvedPlaybackSource,
} from "../utils/resolvePlaybackSource";
import { useNetworkPanel } from "../composables/useNetworkPanel";
import ConfirmDialog from "../components/ConfirmDialog.vue";
import CustomSelect from "../components/CustomSelect.vue";
import NetworkConnectionsView from "../components/network/NetworkConnectionsView.vue";
import NetworkBrowserView from "../components/network/NetworkBrowserView.vue";
import NetworkPathBar from "../components/network/NetworkPathBar.vue";
import NetworkConnectionModal from "../components/network/NetworkConnectionModal.vue";
import { settingsLocale, translateSettingsText } from "../i18n";

const props = defineProps<{
    history: HistoryEntry[];
    currentUrl: string;
    isFileLoaded: boolean;
    isVisible: boolean;
}>();

const {
    viewMode,
    activeConnectionLabel,
    networkConnections,
    sortedNetworkConnections,
    onlineConnectionIds,
    connectionSortMode,
    setConnectionSortMode,
    networkEntries,
    networkSortField,
    networkSortDirection,
    setNetworkSort,
    pathCrumbs,
    parentPath,
    returnTargetPath,
    clearReturnTarget,
    selectedConnection,
    selectedConnectionConfig,
    networkPath,
    isLoading,
    isRefreshing,
    connectionStatus,
    errorMessage,
    openEntry,
    onRefresh,
    onSaveConnection,
    onCreateConnection,
    setEditingConnectionId,
    onDeleteConnection,
    onDiscoverConnections,
    onOpenBrowser,
    resetBrowserToRootWhenVisible,
    onBackToConnections,
    onBrowsePath,
    buildPlayRequest,
    getAncestorPaths,
    hasFiles,
} = useNetworkPanel(() => props.isVisible);

const emit = defineEmits<{
    (e: "play-network", payload: NetworkPlayRequest): void;
}>();

const tr = (text: string): string =>
    translateSettingsText(settingsLocale.value, text);

const isCreateModalOpen = ref(false);
const isCreatingConnection = ref(false);
const createError = ref("");
const isDeleteModalOpen = ref(false);
const isDeletingConnection = ref(false);
const deleteError = ref("");
const pendingDeleteConnection = ref<NetworkConnection | null>(null);
const isSwitchingView = ref(false);
const isDiscovering = ref(false);
const editingConnectionId = ref<string | null>(null);
const canDiscoverConnections = true;
const currentResolvedSource = ref<ResolvedPlaybackSource | null>(null);
let resolveCurrentSourceSequence = 0;

watch(
    () => props.isFileLoaded,
    (isFileLoaded) => {
        if (isFileLoaded) clearReturnTarget();
    },
);

watch(
    () => props.isVisible,
    (isVisible, wasVisible) => {
        if (!isVisible || wasVisible) return;
        void resetBrowserToRootWhenVisible();
    },
);

watch(
    () => props.currentUrl,
    async (currentUrl) => {
        const sequence = ++resolveCurrentSourceSequence;
        currentResolvedSource.value = null;
        const trimmed = currentUrl.trim();
        if (!trimmed) return;
        try {
            const source = await resolvePlaybackSource(trimmed);
            if (sequence === resolveCurrentSourceSequence) {
                currentResolvedSource.value = source;
            }
        } catch {
            // Entry highlighting can fall back to the current URL.
        }
    },
    { immediate: true },
);

type SupportedProtocol = "webdav" | "smb" | "ftp" | "http-dlna";

type ProtocolOption = {
    value: SupportedProtocol;
    label: string;
};

const protocolOptions: ProtocolOption[] = [
    { value: "webdav", label: "WebDAV" },
    { value: "smb", label: "SMB" },
    { value: "http-dlna", label: "HTTP DLNA" },
];

const formatPlaybackTime = (value: number) => {
    const totalSeconds = Math.max(0, Math.floor(value || 0));
    const hours = Math.floor(totalSeconds / 3600);
    const minutes = Math.floor((totalSeconds % 3600) / 60);
    const seconds = totalSeconds % 60;

    if (hours > 0) {
        return `${hours}:${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}`;
    }
    return `${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}`;
};

const networkSortValue = computed({
    get: () => `${networkSortField.value}:${networkSortDirection.value}`,
    set: (value: string) => {
        const [field, direction] = value.split(":");
        if (
            (field === "name" || field === "added") &&
            (direction === "asc" || direction === "desc")
        ) {
            setNetworkSort(field, direction);
        }
    },
});

const networkSortOptions = computed(() => [
    { value: "name:asc", label: tr("Alphabetical (A–Z)") },
    { value: "name:desc", label: tr("Alphabetical (Z–A)") },
    { value: "added:desc", label: tr("Date added (newest)") },
    { value: "added:asc", label: tr("Date added (oldest)") },
]);

const connectionSortOptions = computed(() => [
    { value: "online", label: tr("Online") },
    { value: "newest", label: tr("Newest") },
    { value: "name:asc", label: tr("Alphabetical (A–Z)") },
    { value: "name:desc", label: tr("Alphabetical (Z–A)") },
]);

const createForm = reactive({
    label: "",
    protocol: "webdav" as SupportedProtocol,
    baseUrl: "",
    host: "",
    share: "",
    group: "",
    port: "21",
    username: "",
    password: "",
    defaultPath: "/",
});

const isWebdavProtocol = computed(() => createForm.protocol === "webdav");
const isSmbProtocol = computed(() => createForm.protocol === "smb");
const isFtpProtocol = computed(() => createForm.protocol === "ftp");
const isHttpDlnaProtocol = computed(() => createForm.protocol === "http-dlna");
const requiresAuthFields = computed(
    () =>
        isWebdavProtocol.value || isSmbProtocol.value || isFtpProtocol.value,
);
const serverFieldLabel = computed(() => {
    if (isHttpDlnaProtocol.value) return tr("Device URL");
    return tr("Server URL");
});
const serverFieldPlaceholder = computed(() => {
    if (isHttpDlnaProtocol.value) return "http://192.168.31.66:8200/MediaServer";
    return "http://192.168.31.25:5244/dav";
});
const defaultPathLabel = computed(() => {
    if (isHttpDlnaProtocol.value) return tr("Content Path");
    return tr("Default Path");
});
const selectedProtocolLabel = computed(
    () =>
        protocolOptions.find((option) => option.value === createForm.protocol)?.label ??
        "WebDAV",
);

const resetCreateForm = () => {
    createForm.label = "";
    createForm.protocol = "webdav";
    createForm.baseUrl = "";
    createForm.host = "";
    createForm.share = "";
    createForm.group = "";
    createForm.port = "21";
    createForm.username = "";
    createForm.password = "";
    createForm.defaultPath = "/";
    createError.value = "";
};

const openCreateModal = () => {
    editingConnectionId.value = null;
    setEditingConnectionId(null);
    resetCreateForm();
    isCreateModalOpen.value = true;
};

const smbLocationFields = (baseUrl: string) => {
    const match = baseUrl.match(/^smb:\/\/([^/?#]+)\/?(.*)$/i);
    const authority = match?.[1] ?? baseUrl;
    const userInfoEnd = match ? authority.lastIndexOf("@") + 1 : 0;
    return {
        host: authority.slice(userInfoEnd),
        share: match?.[2] ?? "",
        userInfo: authority.slice(0, userInfoEnd),
    };
};

const smbUserInfoDecoder = new TextDecoder("utf-8", { ignoreBOM: true });
const decodeSmbUserInfo = (value: string) =>
    value.replace(/(?:%[\da-f]{2})+/gi, (escaped) => {
        const bytes = Uint8Array.from(escaped.match(/[\da-f]{2}/gi) ?? [], (hex) => Number.parseInt(hex, 16));
        return smbUserInfoDecoder.decode(bytes);
    });

const smbCredentialFields = (connection: NetworkConnection) => {
    let username = connection.username.trim();
    let password = connection.password;
    if (!connection.smbUseExplicitCredentials && (!username || !password)) {
        try {
            const url = new URL(connection.baseUrl);
            if (url.protocol === "smb:") {
                if (!username) username = decodeSmbUserInfo(url.username);
                if (!password) password = decodeSmbUserInfo(url.password);
            }
        } catch {
            // The host field still shows an invalid address so it can be corrected.
        }
    }
    const delimiter = username.indexOf(";");
    if (delimiter < 0) return { group: "", username: username.trim(), password };
    return {
        group: username.slice(0, delimiter).trim(),
        username: username.slice(delimiter + 1).trim(),
        password,
    };
};

const openEditModal = (connection: NetworkConnection) => {
    const storedProtocol = connection.protocol.trim().toLowerCase();
    const formProtocol = storedProtocol === "samba" ? "smb" : storedProtocol;
    const protocol = protocolOptions.find((option) => option.value === formProtocol)?.value ?? "webdav";
    const normalizedBaseUrl = connection.baseUrl || "";
    const normalizedDefaultPath = connection.defaultPath || "/";

    editingConnectionId.value = connection.id;
    setEditingConnectionId(connection.id);
    createForm.label = connection.label || "WebDAV";
    createForm.protocol = protocol;
    createForm.baseUrl = normalizedBaseUrl;
    createForm.host = "";
    createForm.share = "";
    createForm.group = "";
    createForm.port = "21";
    createForm.username = connection.username || "";
    createForm.password = connection.password || "";
    createForm.defaultPath = normalizedDefaultPath;

    if (protocol === "smb") {
        const credentials = smbCredentialFields(connection);
        createForm.group = credentials.group;
        createForm.username = credentials.username;
        createForm.password = credentials.password;
        const { host, share } = smbLocationFields(normalizedBaseUrl);
        createForm.host = host;
        createForm.share = share;
    }

    if (protocol === "ftp") {
        try {
            const parsed = new URL(normalizedBaseUrl);
            createForm.host = parsed.hostname || "";
            createForm.port = parsed.port || "21";
        } catch {
            createForm.host = normalizedBaseUrl.replace(/^ftp:\/\//i, "");
            createForm.port = "21";
        }
    }

    createError.value = "";
    isCreateModalOpen.value = true;
};

const closeCreateModal = () => {
    if (isCreatingConnection.value) return;
    isCreateModalOpen.value = false;
    editingConnectionId.value = null;
    setEditingConnectionId(null);
    createError.value = "";
};

const closeDeleteModal = (force = false) => {
    if (isDeletingConnection.value && !force) return;
    isDeleteModalOpen.value = false;
    pendingDeleteConnection.value = null;
    deleteError.value = "";
};

const onEntryClick = async (entry: NetworkFileRow) => {
    if (entry.type === "FILE") {
        try {
            const request = buildPlayRequest(entry);
            clearReturnTarget();
            emit("play-network", request);
        } catch (error) {
            maybeOpenSmbCredentialsEditor(error);
        }
        return;
    }
    if (isLoading.value) return;
    try {
        await openEntry(entry);
    } catch (error) {
        maybeOpenSmbCredentialsEditor(error);
    }
};

const onOpenConnectionBrowser = async (connectionId: string) => {
    if (isSwitchingView.value) return;
    isSwitchingView.value = true;
    await nextTick();
    try {
        await onOpenBrowser(connectionId);
        maybeOpenSmbCredentialsEditor(errorMessage.value);
    } finally {
        isSwitchingView.value = false;
    }
};

const visibleNetworkEntries = computed(() =>
    {
        const historyByPath = new Map(
            props.history.map((entry) => [normalizePlaybackKey(entry.path), entry]),
        );
        const currentSource = currentResolvedSource.value;
        const normalizedCurrentUrl = normalizePlaybackKey(
            currentSource?.playbackKey ?? props.currentUrl,
        );
        const selectedProtocol =
            selectedConnectionConfig.value?.protocol?.trim().toLowerCase() ?? "";
        const activeFolderPaths = new Set<string>();

        if (currentSource?.kind === "webdav") {
            const selectedConnectionId = selectedConnectionConfig.value?.id ?? "";
            if (
                selectedProtocol === "webdav" &&
                currentSource.connectionId === selectedConnectionId
            ) {
                getAncestorPaths(currentSource.filePath).forEach((path) =>
                    activeFolderPaths.add(path),
                );
            }
        } else if (currentSource?.kind === "dlna") {
            const selectedConnectionId = selectedConnectionConfig.value?.id ?? "";
            if (
                (selectedProtocol === "http-dlna" || selectedProtocol === "dlna") &&
                currentSource.connectionId === selectedConnectionId
            ) {
                const activeParentPath = currentSource.parentPath;
                if (activeParentPath) {
                    activeFolderPaths.add(activeParentPath);
                    getAncestorPaths(activeParentPath).forEach((path) =>
                        activeFolderPaths.add(path),
                    );
                }
            }
        } else if (currentSource?.kind === "smb") {
            const selectedConnectionId = selectedConnectionConfig.value?.id ?? "";
            if (
                (selectedProtocol === "smb" || selectedProtocol === "samba") &&
                currentSource.connectionId === selectedConnectionId &&
                currentSource.filePath
            ) {
                getAncestorPaths(currentSource.filePath).forEach((path) =>
                    activeFolderPaths.add(path),
                );
            }
        }

        return networkEntries.value
            .filter((entry) => !entry.isParent)
            .map((entry) => {
                if (entry.type !== "FILE") {
                    return {
                        ...entry,
                        playbackProgressText: "",
                        containsActive: activeFolderPaths.has(entry.path),
                    };
                }
                const playbackKey = entry.playbackKey;
                if (!playbackKey) {
                    return {
                        ...entry,
                        playbackProgressText: "",
                        isActive: false,
                        containsActive: false,
                    };
                }
                const historyEntry = historyByPath.get(playbackKey);
                const duration = historyEntry?.duration ?? 0;
                const position = historyEntry?.lastPosition ?? 0;
                const progressText =
                    Number.isFinite(duration) && duration > 0
                        ? `${formatPlaybackTime(position)}/${formatPlaybackTime(duration)}`
                        : "";
                const playbackProgressText = progressText
                    ? `${progressText} | ${entry.size}`
                    : "";
                const isActive = normalizedCurrentUrl === playbackKey;
                return {
                    ...entry,
                    playbackProgressText,
                    isActive,
                    containsActive: false,
                };
            });
    },
);

const rootPath = computed(() => {
    const protocol =
        selectedConnectionConfig.value?.protocol?.trim().toLowerCase() ?? "webdav";
    return protocol === "http-dlna" || protocol === "dlna" ? "0" : "/";
});
const isAtConnectionRoot = computed(() => networkPath.value === rootPath.value);

const onBackFolderClick = async () => {
    if (isLoading.value) return;
    if (isAtConnectionRoot.value) {
        onBackToConnections();
        return;
    }
    await onBrowsePath(parentPath.value ?? rootPath.value);
};

const onPathCrumbClick = async (path: string) => {
    if (isLoading.value) return;
    if (path === networkPath.value) return;
    await onBrowsePath(path);
};

const refreshDirectory = async () => {
    if (isLoading.value || isSwitchingView.value) return;
    await onRefresh();
};

const onScanConnectionsClick = async () => {
    if (isDiscovering.value) return;
    isDiscovering.value = true;
    try {
        await onDiscoverConnections();
    } finally {
        isDiscovering.value = false;
    }
};

const toErrorMessage = (error: unknown, fallback: string) => {
    if (error instanceof Error && error.message) return error.message;
    if (typeof error === "string" && error) return error;
    return fallback;
};

const isSmbLogonFailure = (error: unknown) => {
    const message = toErrorMessage(error, "").toLowerCase();
    return (
        message.includes("status_logon_failure") ||
        message.includes("0xc000006d") ||
        message.includes("logon_failure")
    );
};

const maybeOpenSmbCredentialsEditor = (error: unknown) => {
    if (!isSmbLogonFailure(error)) return false;
    const connection = selectedConnectionConfig.value;
    if (!connection) return false;
    const protocol = connection.protocol.trim().toLowerCase();
    if (protocol !== "smb" && protocol !== "samba") return false;
    const { username, password } = smbCredentialFields(connection);
    if (username || password) return false;
    openEditModal(connection);
    return true;
};

const hasExplicitScheme = (value: string) => /^[a-z][a-z0-9+.-]*:\/\//i.test(value);

// `host:port/path` typed without a scheme is either rejected by URL parsing or read as an
// opaque URL whose scheme is the host name, which drops the port. Add the default scheme
// here so the saved URL matches what the backend browses.
const normalizeHttpBaseUrl = (value: string) => {
    const trimmed = value.trim();
    if (!trimmed || hasExplicitScheme(trimmed)) return trimmed;
    return `http://${trimmed}`;
};

const buildConnectionBaseUrl = () => {
    if (isSmbProtocol.value) {
        const host = createForm.host.trim();
        const share = createForm.share.trim().replace(/^\/+/, "");
        if (!host) {
            throw new Error("SMB host is required");
        }
        if (editingConnectionId.value && /^smb:\/\//i.test(createForm.baseUrl)) {
            const original = smbLocationFields(createForm.baseUrl);
            if (createForm.host === original.host && createForm.share === original.share) {
                return createForm.baseUrl;
            }
            const authority = host.includes("@") ? host : `${original.userInfo}${host}`;
            return `smb://${authority}/${share}`;
        }
        return `smb://${host}/${share}`;
    }
    if (isFtpProtocol.value) {
        const host = createForm.host.trim();
        const port = createForm.port.trim() || "21";
        if (!host) {
            throw new Error("FTP host is required");
        }
        return `ftp://${host}:${port}`;
    }
    const baseUrl = normalizeHttpBaseUrl(createForm.baseUrl);
    if (!baseUrl) {
        throw new Error(
            isHttpDlnaProtocol.value
                ? "DLNA device URL is required"
                : "Server URL is required",
        );
    }
    return baseUrl;
};

const buildAutoConnectionLabel = (baseUrl: string) => {
    if (isSmbProtocol.value) {
        const { host } = smbLocationFields(baseUrl);
        const share = createForm.share.trim().replace(/^\/+/, "");
        if (host && share) return `${share} @ ${host}`;
        if (host) return host;
        return "Connection";
    }
    if (isFtpProtocol.value) {
        const host = createForm.host.trim();
        return host || "Connection";
    }
    try {
        const parsed = new URL(baseUrl);
        return parsed.hostname || "Connection";
    } catch {
        return "Connection";
    }
};

const onCreateConnectionSubmit = async () => {
    const label = createForm.label.trim();
    const defaultPath = createForm.defaultPath.trim() || "/";
    const isEditing = Boolean(editingConnectionId.value);

    isCreatingConnection.value = true;
    createError.value = "";

    try {
        const baseUrl = buildConnectionBaseUrl();
        const normalizedLabel = label || buildAutoConnectionLabel(baseUrl);
        const shouldRefreshBrowserAfterSave =
            isEditing && viewMode.value === "browser";
        const connection = isEditing
            ? networkConnections.value.find((row) => row.id === editingConnectionId.value)
            : onCreateConnection(createForm.protocol);
        if (!connection) {
            throw new Error("Connection draft is not ready");
        }
        if (isEditing) selectedConnection.value = connection.id;
        let username = requiresAuthFields.value ? createForm.username.trim() : "";
        let password = requiresAuthFields.value ? createForm.password : "";
        let smbUseExplicitCredentials = connection.smbUseExplicitCredentials;
        if (isSmbProtocol.value) {
            const group = createForm.group.trim();
            const original = smbCredentialFields(connection);
            const credentialsUnchanged = group === original.group && username === original.username && password === original.password;
            if (isEditing && credentialsUnchanged) {
                username = connection.username;
                password = connection.password;
            } else {
                if (isEditing || group || username || password || !smbLocationFields(baseUrl).userInfo) {
                    smbUseExplicitCredentials = true;
                }
                if (group) username = `${group};${username}`;
            }
        } else {
            smbUseExplicitCredentials = undefined;
        }
        await onSaveConnection({
            ...connection,
            label: normalizedLabel,
            protocol: createForm.protocol,
            baseUrl,
            username,
            password,
            defaultPath,
            smbUseExplicitCredentials,
            tlsCertificateDer: connection.baseUrl === baseUrl ? connection.tlsCertificateDer : null,
        });
        isCreateModalOpen.value = false;
        editingConnectionId.value = null;
        setEditingConnectionId(null);
        resetCreateForm();
        if (shouldRefreshBrowserAfterSave) {
            await refreshDirectory();
        }
    } catch (error) {
        createError.value = toErrorMessage(
            error,
            isEditing ? "Failed to save connection" : "Failed to create connection",
        );
    } finally {
        isCreatingConnection.value = false;
    }
};

const onDeleteConnectionItem = async (connection: NetworkConnection) => {
    pendingDeleteConnection.value = connection;
    deleteError.value = "";
    isDeleteModalOpen.value = true;
};

const onDeleteConnectionConfirm = async () => {
    const connection = pendingDeleteConnection.value;
    if (!connection) return;
    isDeletingConnection.value = true;
    deleteError.value = "";
    try {
        selectedConnection.value = connection.id;
        await onDeleteConnection();
        const stillExists = networkConnections.value.some(
            (item) => item.id === connection.id,
        );
        if (stillExists) {
            deleteError.value = errorMessage.value || "Failed to delete connection";
            return;
        }
        closeDeleteModal(true);
    } finally {
        isDeletingConnection.value = false;
    }
};

const titleStatusText = computed(() =>
    isLoading.value ? "Loading" : connectionStatus.value,
);

const shouldShowTitleStatus = computed(
    () => titleStatusText.value !== "Connected",
);

const isEditingConnection = computed(() => Boolean(editingConnectionId.value));
const pendingDeleteLabel = computed(
    () =>
        pendingDeleteConnection.value?.label ||
        pendingDeleteConnection.value?.id ||
        tr("this connection"),
);
const deleteConfirmMessage = computed(
    () => `${tr("Delete connection")} "${pendingDeleteLabel.value}"?`,
);
</script>

<template>
    <div class="panel panel--network">
        <div
            class="network-body"
        >
            <div
                class="panel__header network-header"
                :class="{
                    'network-header--connections': viewMode === 'connections',
                    'network-header--browser': viewMode === 'browser',
                }"
            >
            <div class="network-header__main">
                <div
                    class="panel__title network-title"
                    :class="{ 'network-title--browser': viewMode === 'browser' }"
                >
                    <template v-if="viewMode === 'connections'">
                        {{ tr("Network Connections") }}
                    </template>
                    <template v-else>
                        <button
                            class="network-title__connections-link"
                            type="button"
                            :aria-label="tr('Back to network connections')"
                            :title="tr('Back to network connections')"
                            @click="onBackToConnections"
                        >
                            <span class="network-title__connections-label">
                                {{ tr("Network") }}
                            </span>
                            <svg
                                class="network-title__connections-icon"
                                viewBox="0 0 24 24"
                                fill="none"
                                stroke="currentColor"
                                stroke-width="2"
                                stroke-linecap="round"
                                aria-hidden="true"
                            >
                                <path d="M9 6h11M9 12h11M9 18h11M4 6h.01M4 12h.01M4 18h.01" />
                            </svg>
                        </button>
                        <span class="network-title__connections-separator" aria-hidden="true">›</span>
                        <span class="network-title__label" :title="activeConnectionLabel">
                            {{ activeConnectionLabel }}
                        </span>
                        <span
                            v-if="shouldShowTitleStatus"
                            class="network-title__status"
                        >
                            {{ tr(titleStatusText) }}
                        </span>
                        <span
                            v-if="errorMessage"
                            class="network-title__error"
                            :title="errorMessage"
                        >
                            {{ errorMessage }}
                        </span>
                    </template>
                </div>
                <div v-if="viewMode === 'connections'" class="network-header__meta" role="status">
                    {{ networkConnections.length }}
                    {{ tr(networkConnections.length === 1 ? "connection" : "connections") }}
                </div>
            </div>
            <div class="network-header__actions">
                <template v-if="viewMode === 'connections'">
                    <div v-if="networkConnections.length > 1" class="network-sort-control">
                        <CustomSelect
                            :model-value="connectionSortMode"
                            :options="connectionSortOptions"
                            :aria-label="tr('Sort connections')"
                            @update:model-value="setConnectionSortMode"
                        />
                    </div>
                    <button
                        v-if="canDiscoverConnections"
                        class="network-toolbar-button"
                        :class="{ 'network-toolbar-button--scanning': isDiscovering }"
                        type="button"
                        :aria-label="tr(isDiscovering ? 'Scanning…' : 'Scan')"
                        :title="tr(isDiscovering ? 'Scanning…' : 'Scan')"
                        :disabled="isDiscovering"
                        @click="onScanConnectionsClick"
                    >
                        <svg
                            viewBox="0 0 24 24"
                            fill="none"
                            stroke="currentColor"
                            stroke-width="2"
                            stroke-linecap="round"
                            stroke-linejoin="round"
                            aria-hidden="true"
                        >
                            <path d="M21 12a9 9 0 1 1-2.64-6.36" />
                            <path d="M21 3v6h-6" />
                        </svg>
                    </button>
                    <button
                        class="network-toolbar-button network-toolbar-button--primary"
                        type="button"
                        :aria-label="tr('Add connection')"
                        :title="tr('Add connection')"
                        @click="openCreateModal"
                    >
                        <svg
                            viewBox="0 0 24 24"
                            fill="none"
                            stroke="currentColor"
                            aria-hidden="true"
                        >
                            <path
                                d="M12 5v14M5 12h14"
                                stroke-width="2"
                                stroke-linecap="round"
                            />
                        </svg>
                    </button>
                </template>
                <template v-else>
                    <label class="network-sort-control">
                        <CustomSelect
                            v-model="networkSortValue"
                            :options="networkSortOptions"
                            :aria-label="tr('Sort network entries')"
                        />
                    </label>
                    <button
                        class="network-icon-btn"
                        type="button"
                        :aria-label="tr('Refresh')"
                        :title="tr('Refresh')"
                        :disabled="isLoading || isSwitchingView"
                        @click="refreshDirectory"
                    >
                        <svg
                            viewBox="0 0 24 24"
                            fill="none"
                            stroke="currentColor"
                            stroke-width="2"
                            stroke-linecap="round"
                            stroke-linejoin="round"
                        >
                            <path d="M21 12a9 9 0 1 1-2.64-6.36" />
                            <path d="M21 3v6h-6" />
                        </svg>
                    </button>
                </template>
            </div>
            <NetworkPathBar
                v-if="viewMode === 'browser'"
                :crumbs="pathCrumbs"
                :current-path="networkPath"
                :root-path="rootPath"
                :is-loading="isLoading"
                @back="onBackFolderClick"
                @browse="onPathCrumbClick"
            />
        </div>

        <transition name="network-view-switch" mode="out-in">
            <NetworkConnectionsView
                v-if="viewMode === 'connections'"
                key="connections"
                :network-connections="sortedNetworkConnections"
                :online-connection-ids="onlineConnectionIds"
                :selected-connection="selectedConnection"
                @open-browser="onOpenConnectionBrowser"
                @edit="openEditModal"
                @delete="onDeleteConnectionItem"
            />
            <NetworkBrowserView
                v-else
                key="browser"
                :is-visible="props.isVisible"
                :is-loading="isLoading || isSwitchingView"
                :is-refreshing="isRefreshing"
                :network-path="networkPath"
                :return-target-path="returnTargetPath"
                :current-url="props.currentUrl"
                :entries="visibleNetworkEntries"
                :has-files="hasFiles"
                @entry-click="onEntryClick"
            />
        </transition>

        <transition name="network-switch-fade">
            <div
                v-if="isSwitchingView && viewMode === 'connections'"
                class="network-switch-indicator"
                aria-live="polite"
            >
                <div class="network-switch-spinner"></div>
                <div class="network-switch-text">{{ tr("Opening connection...") }}</div>
            </div>
        </transition>
        </div>

        <NetworkConnectionModal
            :open="isCreateModalOpen"
            :is-editing-connection="isEditingConnection"
            :selected-protocol-label="selectedProtocolLabel"
            :protocol-options="protocolOptions"
            :create-form="createForm"
            :is-smb-protocol="isSmbProtocol"
            :is-ftp-protocol="isFtpProtocol"
            :requires-auth-fields="requiresAuthFields"
            :server-field-label="serverFieldLabel"
            :server-field-placeholder="serverFieldPlaceholder"
            :default-path-label="defaultPathLabel"
            :create-error="tr(createError)"
            :is-creating-connection="isCreatingConnection"
            @close="closeCreateModal"
            @submit="onCreateConnectionSubmit"
        />
        <ConfirmDialog
            :open="isDeleteModalOpen"
            :title="tr('Delete Connection')"
            :message="deleteConfirmMessage"
            :confirm-text="isDeletingConnection ? tr('Deleting...') : tr('Delete')"
            :confirm-loading="isDeletingConnection"
            :error-message="tr(deleteError)"
            @cancel="closeDeleteModal"
            @confirm="onDeleteConnectionConfirm"
        />
    </div>
</template>

<style src="../styles/panels.css"></style>
<style src="../styles/network-panel.css"></style>
