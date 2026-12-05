import { computed, nextTick, type Ref, ref, shallowRef } from "vue";
import { invoke } from "@tauri-apps/api/core";
import type {
    NetworkBrowseEntry,
    NetworkBrowseResult,
    NetworkFileRow,
    NetworkConnection,
} from "../types/network";
import { filterNetworkFilesForDisplay } from "../utils/networkEntries";

type PathCrumb = {
    label: string;
    path: string;
};

type DlnaNavigationState = {
    parentById: Map<string, string>;
    nameById: Map<string, string>;
};

type DirectoryReturnTarget = {
    connectionId: string;
    parentPath: string;
    childPath: string;
};

type ActiveBrowse = {
    connectionId: string;
    isRefresh: boolean;
    previousDirectory: { path: string; entries: NetworkFileRow[] };
};

const DLNA_ROOT_ID = "0";

export type NetworkSortField = "name" | "added";
export type NetworkSortDirection = "asc" | "desc";

const normalizePath = (path: string) => {
    const trimmed = path.trim();
    if (!trimmed || trimmed === "/") return "/";
    const withLeading = trimmed.startsWith("/") ? trimmed : `/${trimmed}`;
    return withLeading.replace(/\/+$/, "");
};

const getParentPath = (path: string) => {
    if (!path.startsWith("/")) return null;
    const normalized = normalizePath(path);
    if (normalized === "/") return null;
    const index = normalized.lastIndexOf("/");
    if (index < 0) return null;
    if (index === 0) return "/";
    return normalized.slice(0, index);
};

const normalizeObjectId = (value: string) => {
    const trimmed = value.trim();
    return trimmed.replace(/^\/+/, "") || DLNA_ROOT_ID;
};

const getDlnaAncestorIds = (currentId: string, parentById: ReadonlyMap<string, string>) => {
    const ancestors: string[] = [];
    const visited = new Set([currentId]);
    let cursor = currentId;
    while (cursor !== DLNA_ROOT_ID) {
        const parent = parentById.get(cursor);
        if (!parent || visited.has(parent)) break;
        ancestors.push(parent);
        visited.add(parent);
        cursor = parent;
    }
    return ancestors;
};

const formatSize = (bytes: number | null) => {
    if (bytes == null || Number.isNaN(bytes)) return "—";
    const units = ["B", "KB", "MB", "GB", "TB"];
    let value = bytes;
    let unit = 0;
    while (value >= 1024 && unit < units.length - 1) {
        value /= 1024;
        unit += 1;
    }
    return unit === 0 ? `${Math.round(value)} ${units[unit]}` : `${value.toFixed(1)} ${units[unit]}`;
};

const formatModified = (value: string | null) => value ?? "";

const mapBrowseEntry = (entry: NetworkBrowseEntry): NetworkFileRow => ({
    name: entry.name,
    path: entry.path,
    type: entry.entryType === "dir" ? "DIR" : "FILE",
    playbackKey: entry.playbackKey ?? undefined,
    size: formatSize(entry.size),
    modified: formatModified(entry.modifiedAt),
    modifiedAt: entry.modifiedAt,
    createdAt: entry.createdAt,
});

export const useNetworkBrowser = (
    selectedConnectionId: Ref<string>,
    selectedConnection: Ref<NetworkConnection | null>,
) => {
    const networkPath = ref("/");
    const currentFiles = ref<NetworkFileRow[]>([]);
    const activeBrowse = shallowRef<ActiveBrowse | null>(null);
    const isLoading = computed(() => activeBrowse.value !== null);
    const isRefreshing = computed(() => activeBrowse.value?.isRefresh === true);
    const errorMessage = ref("");
    const sortField = ref<NetworkSortField>("name");
    const sortDirection = ref<NetworkSortDirection>("asc");
    const browseCache = new Map<string, Map<string, NetworkFileRow[]>>();
    const dlnaNavigationByConnection = new Map<string, DlnaNavigationState>();
    const returnTarget = ref<DirectoryReturnTarget | null>(null);
    const isDlnaConnection = computed(() => {
        const protocol = selectedConnection.value?.protocol?.toLowerCase();
        return protocol === "http-dlna" || protocol === "dlna";
    });

    const returnTargetPath = computed(() => {
        const target = returnTarget.value;
        if (
            !target ||
            target.connectionId !== selectedConnectionId.value ||
            target.parentPath !== networkPath.value
        ) {
            return null;
        }
        const normalize = isDlnaConnection.value ? normalizeObjectId : normalizePath;
        return currentFiles.value.find(
            (entry) => entry.type === "DIR" && normalize(entry.path) === target.childPath,
        )?.path ?? null;
    });

    const clearReturnTarget = () => {
        returnTarget.value = null;
    };

    const cancelBrowse = () => {
        activeBrowse.value = null;
    };

    const getConnectionCache = (connectionId: string) => {
        let cache = browseCache.get(connectionId);
        if (!cache) {
            cache = new Map();
            browseCache.set(connectionId, cache);
        }
        return cache;
    };

    const readCache = (connectionId: string, path: string) => {
        const cache = browseCache.get(connectionId);
        if (!cache) return null;
        return cache.get(path) ?? null;
    };

    const writeCache = (connectionId: string, path: string, entries: NetworkFileRow[]) => {
        const cache = getConnectionCache(connectionId);
        cache.set(path, entries);
    };

    const getDlnaNavigation = (connectionId: string) => {
        let state = dlnaNavigationByConnection.get(connectionId);
        if (!state) {
            state = {
                parentById: new Map(),
                nameById: new Map([[DLNA_ROOT_ID, "Root"]]),
            };
            dlnaNavigationByConnection.set(connectionId, state);
        }
        return state;
    };

    const trackDlnaNavigation = (
        connectionId: string,
        currentId: string,
        entries: NetworkBrowseEntry[],
    ) => {
        const state = getDlnaNavigation(connectionId);
        if (!state.nameById.has(currentId)) {
            state.nameById.set(currentId, currentId);
        }
        const ancestorIds = new Set([
            DLNA_ROOT_ID,
            currentId,
            ...getDlnaAncestorIds(currentId, state.parentById),
        ]);
        for (const entry of entries) {
            const childId = normalizeObjectId(entry.path);
            // A link back to an ancestor must keep the existing parent chain.
            if (ancestorIds.has(childId)) continue;
            state.parentById.set(childId, currentId);
            state.nameById.set(childId, entry.name);
        }
    };

    const browse = async (
        path: string,
        mode: "connect" | "browse",
        options: { allowCache?: boolean; revealDepartedFolder?: boolean; isRefresh?: boolean } = {},
    ) => {
        const connectionId = selectedConnectionId.value;
        if (!connectionId) {
            cancelBrowse();
            return false;
        }
        const protocol = selectedConnection.value?.protocol?.toLowerCase() ?? "webdav";
        const isDlna = isDlnaConnection.value;
        const normalize = isDlna ? normalizeObjectId : normalizePath;
        const targetPath = normalize(path);
        const previousPath = networkPath.value;
        if (mode === "connect") clearReturnTarget();

        const pathTrail = options.revealDepartedFolder && targetPath !== previousPath
            ? [previousPath, ...getAncestorPaths(previousPath)]
            : [];
        const targetIndex = pathTrail.indexOf(targetPath);
        const childPath = targetIndex > 0 ? pathTrail[targetIndex - 1] : null;

        const applyDirectory = (directoryPath: string, entries: NetworkFileRow[]) => {
            networkPath.value = directoryPath;
            currentFiles.value = entries;
            if (directoryPath !== previousPath) {
                returnTarget.value = childPath !== null && directoryPath === targetPath
                    ? { connectionId, parentPath: directoryPath, childPath }
                    : null;
            }
        };

        if (options.allowCache) {
            const cached = readCache(connectionId, targetPath);
            if (cached) {
                cancelBrowse();
                applyDirectory(targetPath, cached.map((entry) => ({ ...entry })));
                errorMessage.value = "";
                return true;
            }
        }

        const isDirectoryBrowse = mode === "browse";
        const pendingBrowse = activeBrowse.value;
        // An in-flight browse has already cleared the visible rows. Keep its rollback snapshot.
        const previousDirectory = isDirectoryBrowse && pendingBrowse?.connectionId === connectionId
            ? pendingBrowse.previousDirectory
            : { path: previousPath, entries: isDirectoryBrowse ? [...currentFiles.value] : [] };
        const request = { connectionId, isRefresh: options.isRefresh === true, previousDirectory };
        activeBrowse.value = request;
        const isCurrentBrowse = () => activeBrowse.value === request &&
            selectedConnectionId.value === connectionId;

        // Show the destination while its files load.
        networkPath.value = targetPath;
        currentFiles.value = [];
        errorMessage.value = "";
        try {
            await nextTick();
            if (!isCurrentBrowse()) return false;
            const result = await invoke<NetworkBrowseResult>("browse_network_connection", {
                payload: {
                    connectionId,
                    mode,
                    protocol,
                    path: targetPath,
                },
            });
            if (!isCurrentBrowse()) return false;
            const directoryPath = normalize(result.path);
            if (isDlna) {
                trackDlnaNavigation(connectionId, directoryPath, result.entries);
            }
            const entries = filterNetworkFilesForDisplay(result.entries, isDlna).map(mapBrowseEntry);
            applyDirectory(directoryPath, entries);
            writeCache(connectionId, directoryPath, entries);
            return true;
        } catch (error) {
            if (!isCurrentBrowse()) return false;
            const message =
                error instanceof Error
                    ? error.message
                    : typeof error === "string"
                      ? error
                      : "Network browse failed";
            errorMessage.value = message;
            if (isDirectoryBrowse) {
                networkPath.value = previousDirectory.path;
                currentFiles.value = previousDirectory.entries;
            } else {
                currentFiles.value = [];
            }
            throw error;
        } finally {
            if (activeBrowse.value === request) cancelBrowse();
        }
    };

    const connect = async () => browse(networkPath.value, "connect");

    const refresh = async () => browse(networkPath.value, "browse", { isRefresh: true });

    const openDirectory = (path: string, options?: { revealDepartedFolder?: boolean }) =>
        browse(path, "browse", { allowCache: true, ...options });

    const getAncestorPaths = (path: string) => {
        const connectionId = selectedConnectionId.value;
        if (!connectionId) return [] as string[];

        if (!isDlnaConnection.value) {
            const ancestors: string[] = [];
            let cursor = getParentPath(path);
            while (cursor) {
                ancestors.push(cursor);
                cursor = getParentPath(cursor);
            }
            return ancestors;
        }

        const { parentById } = getDlnaNavigation(connectionId);
        return getDlnaAncestorIds(normalizeObjectId(path), parentById);
    };

    const parentPath = computed(() => {
        const connectionId = selectedConnectionId.value;
        if (!connectionId) return null;
        if (!isDlnaConnection.value) {
            return getParentPath(networkPath.value);
        }
        const currentId = normalizeObjectId(networkPath.value);
        if (currentId === DLNA_ROOT_ID) return null;
        const state = getDlnaNavigation(connectionId);
        return state.parentById.get(currentId) ?? null;
    });

    const pathCrumbs = computed<PathCrumb[]>(() => {
        const connectionId = selectedConnectionId.value;
        if (!connectionId) return [];
        if (!isDlnaConnection.value) {
            const normalized = networkPath.value || "/";
            if (normalized === "/") return [];
            const segments = normalized.split("/").filter(Boolean);
            const crumbs: PathCrumb[] = [];
            let current = "";
            for (const segment of segments) {
                current += `/${segment}`;
                crumbs.push({ label: segment, path: current });
            }
            return crumbs;
        }

        const state = getDlnaNavigation(connectionId);
        const currentId = normalizeObjectId(networkPath.value);
        return [currentId, ...getDlnaAncestorIds(currentId, state.parentById)]
            .filter((id) => id !== DLNA_ROOT_ID)
            .reverse()
            .map((id) => ({
                label: state.nameById.get(id) ?? id,
                path: id,
            }));
    });

    const sortedEntries = computed(() => {
        const entries = [...currentFiles.value];
        const direction = sortDirection.value === "asc" ? 1 : -1;
        const dateValue = (entry: NetworkFileRow) => {
            // WebDAV exposes creationdate as the closest equivalent to “date
            // added”. Older servers may omit it, so use last-modified as a
            // useful fallback and place entries without either value last.
            const raw = entry.createdAt || entry.modifiedAt || "";
            const value = raw ? Date.parse(raw) : Number.NaN;
            return Number.isFinite(value) ? value : null;
        };
        entries.sort((left, right) => {
            // Keep folders together at the top in every sort mode, matching the
            // existing network-browser behavior.
            if (left.type !== right.type) return left.type === "DIR" ? -1 : 1;

            let comparison = 0;
            if (sortField.value === "added") {
                const leftDate = dateValue(left);
                const rightDate = dateValue(right);
                if (leftDate !== null && rightDate !== null) {
                    comparison = leftDate - rightDate;
                } else if (leftDate !== null) {
                    return -1;
                } else if (rightDate !== null) {
                    return 1;
                }
            }
            if (comparison === 0) {
                comparison = left.name.localeCompare(right.name, undefined, {
                    sensitivity: "base",
                    numeric: true,
                });
            }
            return comparison * direction;
        });
        return entries;
    });

    const networkEntries = computed(() => {
        const entries = [...sortedEntries.value];
        if (parentPath.value) {
            entries.unshift({
                name: "..",
                path: parentPath.value,
                type: "DIR",
                size: "—",
                modified: "",
                isParent: true,
            });
        }
        return entries;
    });

    const hasFiles = computed(() => currentFiles.value.length > 0);

    return {
        networkPath,
        currentFiles,
        networkEntries,
        pathCrumbs,
        parentPath,
        returnTargetPath,
        clearReturnTarget,
        isLoading,
        isRefreshing,
        errorMessage,
        sortField,
        sortDirection,
        sortedEntries,
        hasFiles,
        connect,
        cancelBrowse,
        refresh,
        openDirectory,
        getAncestorPaths,
        normalizePath,
        getParentPath,
    };
};
