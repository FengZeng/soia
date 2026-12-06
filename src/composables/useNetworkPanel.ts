import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import type { NetworkConnection, NetworkFileRow, NetworkPlayRequest } from "../types/network";
import {
    NETWORK_START_AT_ROOT_SETTING_LABEL,
    SETTINGS_UPDATED_EVENT,
} from "../mock/settings";
import { useNetworkConnections } from "./useNetworkConnections";
import { useNetworkReachability } from "./useNetworkReachability";
import {
    useNetworkBrowser,
    type NetworkSortDirection,
    type NetworkSortField,
} from "./useNetworkBrowser";
import {
    createDebouncedUiStateSaver,
    loadUiState as loadUiStateStore,
} from "./useUiStateStore";

const connectionSortModes = ["newest", "online", "name:asc", "name:desc"] as const;
type ConnectionSortMode = (typeof connectionSortModes)[number];

type StoredNetworkState = {
    selectedConnection?: string;
    path?: string;
    sortField?: NetworkSortField;
    sortDirection?: NetworkSortDirection;
    connectionSortMode?: ConnectionSortMode | "default";
};

type StoredSettingGroups = Array<{
    title: string;
    items: Array<{ label: string; value: string }>;
}>;

type StoredSettingsState = {
    settings?: {
        groups?: StoredSettingGroups;
    };
};

type SettingsUpdatedDetail = {
    groups?: StoredSettingGroups;
};

type NetworkPanelViewMode = "connections" | "browser";

const isSettingEnabled = (
    groups: StoredSettingGroups | undefined,
    label: string,
): boolean =>
    groups
        ?.flatMap((group) => group.items)
        .find((item) => item.label === label)
        ?.value === "On";

export const useNetworkPanel = (isVisible: () => boolean) => {
    const {
        connections,
        probeConnections,
        discoveryRevision,
        selectedConnectionId,
        selectedConnection,
        setEditingConnectionId,
        loadConnections,
        createConnection,
        saveSelectedConnection,
        deleteSelectedConnection,
        discoverConnections: onDiscoverConnections,
    } = useNetworkConnections();
    const browser = useNetworkBrowser(selectedConnectionId, selectedConnection);
    const viewMode = ref<NetworkPanelViewMode>("connections");
    const { onlineConnectionIds } = useNetworkReachability(
        probeConnections,
        discoveryRevision,
        () => isVisible() && viewMode.value === "connections",
    );
    const connectionSortPreference = ref<ConnectionSortMode>();
    const connectionSortMode = computed(() => connectionSortPreference.value ?? "online");
    const setConnectionSortMode = (value: string) => {
        const storedMode = value === "default" ? "newest" : value;
        const mode = connectionSortModes.find((option) => option === storedMode);
        if (mode) connectionSortPreference.value = mode;
    };
    const sortedNetworkConnections = computed(() => {
        const mode = connectionSortMode.value;
        const sorted = [...connections.value];
        if (mode === "newest") {
            return sorted.reverse().sort((left, right) => {
                if (left.addedOrder == null || right.addedOrder == null) {
                    return Number(left.addedOrder == null) - Number(right.addedOrder == null);
                }
                return right.addedOrder - left.addedOrder || left.id.localeCompare(right.id);
            });
        }
        if (mode === "online") {
            const onlineIds = onlineConnectionIds.value;
            return sorted.sort((left, right) =>
                Number(onlineIds.has(right.id)) - Number(onlineIds.has(left.id)),
            );
        }

        const direction = mode === "name:asc" ? 1 : -1;
        return sorted.sort((left, right) => direction * left.label.localeCompare(
            right.label, undefined, { sensitivity: "base", numeric: true },
        ));
    });
    const hasConnected = ref(false);
    let browserVisit = 0;
    const shouldStartAtRoot = ref(false);
    const activeConnectionLabel = computed(
        () => selectedConnection.value?.label || "Network",
    );
    const connectionStatus = computed(() =>
        browser.errorMessage.value
            ? "Error"
            : hasConnected.value
              ? "Connected"
              : "Idle",
    );

    const uiStateSaver = createDebouncedUiStateSaver(300);
    let hasRestoredUiState = false;

    const toErrorMessage = (error: unknown, fallback: string) => {
        if (error instanceof Error && error.message) return error.message;
        if (typeof error === "string" && error) return error;
        return fallback;
    };

    const saveUiState = () => {
        if (!hasRestoredUiState) return;
        const protocol = selectedConnection.value?.protocol?.toLowerCase() ?? "webdav";
        const isDlna = protocol === "http-dlna" || protocol === "dlna";
        uiStateSaver.saveDebounced({
            network: {
                selectedConnection: selectedConnectionId.value,
                path: isDlna ? "0" : browser.networkPath.value,
                sortField: browser.sortField.value,
                sortDirection: browser.sortDirection.value,
                connectionSortMode: connectionSortPreference.value,
            },
        });
    };

    const getRootPathForSelectedConnection = () => {
        const protocol = selectedConnection.value?.protocol?.toLowerCase() ?? "webdav";
        return protocol === "http-dlna" || protocol === "dlna" ? "0" : "/";
    };

    const applySettingsGroups = (groups?: StoredSettingGroups) => {
        shouldStartAtRoot.value = isSettingEnabled(
            groups,
            NETWORK_START_AT_ROOT_SETTING_LABEL,
        );
    };

    const loadStoredUiState = async () => {
        const stored = await loadUiStateStore<
            { network?: StoredNetworkState } & StoredSettingsState
        >();
        applySettingsGroups(stored?.settings?.groups);
        const network = stored?.network;
        if (connectionSortPreference.value === undefined && network?.connectionSortMode) {
            setConnectionSortMode(network.connectionSortMode);
        }
        if (network?.selectedConnection) {
            selectedConnectionId.value = network.selectedConnection;
        }
        if (network?.path) {
            browser.networkPath.value = shouldStartAtRoot.value
                ? getRootPathForSelectedConnection()
                : selectedConnection.value?.protocol === "http-dlna"
                  ? "0"
                  : browser.normalizePath(network.path);
        }
        if (network?.sortField === "name" || network?.sortField === "added") {
            browser.sortField.value = network.sortField;
        }
        if (network?.sortDirection === "asc" || network?.sortDirection === "desc") {
            browser.sortDirection.value = network.sortDirection;
        }
    };

    const onSettingsUpdated = (event: Event) => {
        const customEvent = event as CustomEvent<SettingsUpdatedDetail>;
        applySettingsGroups(customEvent.detail?.groups);
    };

    const onConnect = async () => {
        const visit = browserVisit;
        const connectionId = selectedConnectionId.value;
        const isCurrentVisit = () => viewMode.value === "browser" &&
            browserVisit === visit && selectedConnectionId.value === connectionId;
        try {
            await saveSelectedConnection();
            if (isCurrentVisit() && await browser.connect()) {
                hasConnected.value = true;
            }
        } catch (error) {
            if (!isCurrentVisit()) return;
            hasConnected.value = false;
            browser.errorMessage.value = toErrorMessage(
                error,
                "Failed to connect network server",
            );
        }
    };

    const onOpenBrowser = async (connectionId?: string) => {
        if (connectionId) {
            selectedConnectionId.value = connectionId;
        }
        const connection = selectedConnection.value;
        if (!connection) return;
        browserVisit += 1;
        browser.cancelBrowse();
        browser.networkPath.value = shouldStartAtRoot.value
            ? getRootPathForSelectedConnection()
            : connection.protocol === "http-dlna"
              ? "0"
              : browser.normalizePath(connection.defaultPath || "/");
        viewMode.value = "browser";
        await onConnect();
    };

    const resetBrowserToRootWhenVisible = async () => {
        if (!shouldStartAtRoot.value) return;
        if (viewMode.value !== "browser") return;
        browser.clearReturnTarget();
        const rootPath = getRootPathForSelectedConnection();
        if (!hasConnected.value && !browser.isLoading.value) {
            browser.networkPath.value = rootPath;
            return;
        }
        if (browser.networkPath.value === rootPath && browser.currentFiles.value.length) {
            return;
        }
        try {
            if (await openDirectory(rootPath, { rememberPath: false })) {
                hasConnected.value = true;
            }
        } catch (error) {
            browser.errorMessage.value = toErrorMessage(
                error,
                "Failed to open network root",
            );
        }
    };

    const onBackToConnections = () => {
        browserVisit += 1;
        browser.cancelBrowse();
        viewMode.value = "connections";
    };

    const onRefresh = async () => {
        try {
            if (await browser.refresh()) hasConnected.value = true;
        } catch (error) {
            browser.errorMessage.value = toErrorMessage(
                error,
                "Failed to refresh directory",
            );
        }
    };

    const setNetworkSort = (
        field: NetworkSortField,
        direction: NetworkSortDirection,
    ) => {
        browser.sortField.value = field;
        browser.sortDirection.value = direction;
        saveUiState();
    };

    const onSaveConnection = async (updated?: NetworkConnection) => {
        try {
            await saveSelectedConnection(updated);
            browser.errorMessage.value = "";
        } catch (error) {
            browser.errorMessage.value = toErrorMessage(
                error,
                "Failed to save connection",
            );
            throw error;
        }
    };

    const onCreateConnection = (protocol = "webdav") => {
        onBackToConnections();
        return createConnection(protocol);
    };

    const onDeleteConnection = async () => {
        try {
            await deleteSelectedConnection();
            browser.currentFiles.value = [];
            browser.errorMessage.value = "";
            hasConnected.value = false;
            onBackToConnections();
        } catch (error) {
            browser.errorMessage.value = toErrorMessage(
                error,
                "Failed to delete connection",
            );
        }
    };

    const openEntry = async (entry: NetworkFileRow) => {
        if (entry.type !== "DIR") return;
        await openDirectory(entry.path);
    };

    const onBrowsePath = async (path: string) => {
        await openDirectory(path, { revealDepartedFolder: true });
    };

    const openDirectory = async (
        path: string,
        { rememberPath = true, revealDepartedFolder = false }: {
            rememberPath?: boolean;
            revealDepartedFolder?: boolean;
        } = {},
    ) => {
        const applied = await browser.openDirectory(path, { revealDepartedFolder });
        if (!applied || !rememberPath) return applied;
        const connection = selectedConnection.value;
        if (connection) {
            connection.defaultPath = browser.networkPath.value;
        }
        // `defaultPath` is the shared last-opened directory for this connection.
        // Persist it after a successful browse so remote clients can resume here too.
        await saveSelectedConnection();
        return true;
    };

    const buildPlayRequest = (entry: NetworkFileRow): NetworkPlayRequest => {
        if (!entry.playbackKey) {
            throw new Error("Network file is missing playback key");
        }
        return {
            playbackKey: entry.playbackKey,
            displayName: entry.name,
        };
    };

    watch(
        [selectedConnectionId, browser.networkPath, browser.sortField, browser.sortDirection, connectionSortPreference],
        saveUiState,
    );

    watch(
        selectedConnection,
        (connection) => {
            if (!connection) return;
            if (!connection.defaultPath) {
                connection.defaultPath =
                    connection.protocol === "http-dlna" ? "0" : "/";
            }
        },
        { immediate: true },
    );

    watch(
        () => selectedConnectionId.value,
        () => {
            hasConnected.value = false;
        },
    );

    onMounted(async () => {
        if (typeof window !== "undefined") {
            window.addEventListener(SETTINGS_UPDATED_EVENT, onSettingsUpdated);
        }
        try {
            await loadConnections();
        } catch {
            // Preferences and device discovery are available without saved connections.
        }
        await loadStoredUiState();
        hasRestoredUiState = true;
        saveUiState();
        try {
            await onDiscoverConnections();
        } catch {
            // Keep startup non-blocking even when discovery fails.
        }
        if (!selectedConnection.value && connections.value.length > 0) {
            selectedConnectionId.value = connections.value[0].id;
        }
    });

    onUnmounted(() => {
        if (typeof window === "undefined") return;
        window.removeEventListener(SETTINGS_UPDATED_EVENT, onSettingsUpdated);
    });

    return {
        viewMode,
        activeConnectionLabel,
        networkConnections: connections,
        sortedNetworkConnections,
        onlineConnectionIds,
        connectionSortMode,
        setConnectionSortMode,
        selectedConnection: selectedConnectionId,
        selectedConnectionConfig: selectedConnection,
        setEditingConnectionId,
        networkEntries: browser.networkEntries,
        networkSortField: browser.sortField,
        networkSortDirection: browser.sortDirection,
        setNetworkSort,
        pathCrumbs: browser.pathCrumbs,
        parentPath: browser.parentPath,
        returnTargetPath: browser.returnTargetPath,
        clearReturnTarget: browser.clearReturnTarget,
        networkPath: browser.networkPath,
        isLoading: browser.isLoading,
        isRefreshing: browser.isRefreshing,
        connectionStatus,
        errorMessage: browser.errorMessage,
        hasFiles: browser.hasFiles,
        openEntry,
        onBrowsePath,
        onConnect,
        onRefresh,
        onSaveConnection,
        onCreateConnection,
        onDeleteConnection,
        onDiscoverConnections,
        onOpenBrowser,
        resetBrowserToRootWhenVisible,
        onBackToConnections,
        buildPlayRequest,
        getAncestorPaths: browser.getAncestorPaths,
    };
};
