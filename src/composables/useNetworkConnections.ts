import { computed, ref, toRaw } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type { NetworkConnection } from "../types/network";

const shouldUseMockConnections = import.meta.env.DEV;
const mdnsSmbService = "_smb._tcp.local";

const protocolIdPrefix = (protocol: string) => {
    const normalized = protocol.trim().toLowerCase();
    if (normalized === "smb" || normalized === "samba") return "smb";
    if (normalized === "http-dlna" || normalized === "dlna") return "dlna";
    if (normalized === "ftp") return "ftp";
    return "webdav";
};

const createConnectionId = (protocol = "webdav") =>
    `${protocolIdPrefix(protocol)}-${Date.now()}`;
const createDlnaConnectionId = (usn: string, index: number) =>
    `dlna-${usn.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 40) || index}`;

const normalizeGeneratedConnectionIdForProtocol = (
    id: string,
    protocol: string,
) => {
    const expectedPrefix = protocolIdPrefix(protocol);
    const generatedMatch = id.trim().match(/^(webdav|smb|dlna|ftp)-(\d+)$/i);
    if (!generatedMatch) return id;
    const currentPrefix = generatedMatch[1]?.toLowerCase();
    if (currentPrefix === expectedPrefix) return id;
    return `${expectedPrefix}-${generatedMatch[2]}`;
};

type DiscoveredNetworkConnection = {
    protocol: string;
    usn: string | null;
    location: string;
    friendlyName: string | null;
    server: string | null;
    st: string | null;
    smbAliases?: Array<{ hostname: string; usn: string }>;
};

type NetworkDiscoveryFoundPayload = {
    scanId: string | null;
    connection: DiscoveredNetworkConnection;
};

type DiscoveryScan = {
    id: string;
    updatedIds: Set<string>;
    deletedKeys: Set<string>;
    deletedSmbAliases: Map<string, Set<string>>;
};

type SmbAlias = { hostnameKey: string; usn: string };

type SmbDiscoverySnapshot = {
    endpoints: Set<string>;
    aliasesByAddress: Map<string, SmbAlias[]>;
    addressByHostname: Map<string, string | null>;
    endpointsByUsn: Map<string, Set<string>>;
};

const smbAliasIdentity = ({ hostnameKey, usn }: SmbAlias) => `${hostnameKey}/${usn}`;

const hostFromLocation = (location: string) => {
    try {
        const url = new URL(location);
        return url.hostname || null;
    } catch {
        return null;
    }
};

const parseSmbRootEndpoint = (location: string) => {
    try {
        const url = new URL(location.trim());
        const host = url.hostname.toLowerCase().replace(/\.$/, "");
        if (
            url.protocol !== "smb:" || !host || url.search || url.hash ||
            (url.pathname && url.pathname !== "/")
        ) {
            return null;
        }
        return { host, port: url.port || "445" };
    } catch {
        return null;
    }
};

const smbRootEndpoint = (location: string) => {
    const endpoint = parseSmbRootEndpoint(location);
    return endpoint ? `${endpoint.host}:${endpoint.port}` : null;
};

const isIpAddress = (host: string) =>
    host.startsWith("[") ||
    (/^\d{1,3}(\.\d{1,3}){3}$/.test(host) && host.split(".").every((part) => Number(part) <= 255));

const normalizeSmbHostname = (hostname: string) => {
    const host = hostname.trim().toLowerCase().replace(/\.$/, "");
    if (!host || isIpAddress(host)) return null;
    if (!host.split(".").every((label) => /^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$/.test(label))) return null;
    return host;
};

const verifiedSmbAliases = (connection: DiscoveredNetworkConnection): SmbAlias[] => {
    const endpoint = parseSmbRootEndpoint(connection.location);
    if (!endpoint || !isIpAddress(endpoint.host) || !connection.smbAliases) return [];
    const aliases: SmbAlias[] = [];
    for (const { hostname, usn } of connection.smbAliases) {
        const host = normalizeSmbHostname(hostname);
        const instance = usn.trim().toLowerCase();
        if (host && instance) aliases.push({ hostnameKey: `smb:${host}:${endpoint.port}`, usn: instance });
    }
    return aliases;
};

const smbHostnameFallback = (connection: DiscoveredNetworkConnection): SmbAlias | undefined => {
    if (connection.st !== mdnsSmbService || !connection.server || !connection.usn) return;
    const endpoint = parseSmbRootEndpoint(connection.location);
    const host = normalizeSmbHostname(connection.server);
    if (!endpoint || !host || endpoint.host !== host) return;
    return { hostnameKey: `smb:${host}:${endpoint.port}`, usn: connection.usn.trim().toLowerCase() };
};

const collectSmbDiscoverySnapshot = (devices: DiscoveredNetworkConnection[]): SmbDiscoverySnapshot => {
    const endpoints = new Set<string>();
    const aliasesByAddress = new Map<string, SmbAlias[]>();
    const addressByHostname = new Map<string, string | null>();
    const endpointsByUsn = new Map<string, Set<string>>();
    for (const device of devices) {
        if (protocolIdPrefix(device.protocol) !== "smb") continue;
        const endpoint = smbRootEndpoint(device.location);
        if (!endpoint) continue;
        const key = `smb:${endpoint}`;
        endpoints.add(key);
        const aliases = verifiedSmbAliases(device);
        const fallback = smbHostnameFallback(device);
        const identities = fallback ? [fallback] : aliases;
        for (const { usn } of identities) {
            const known = endpointsByUsn.get(usn);
            if (known) known.add(key);
            else endpointsByUsn.set(usn, new Set([key]));
        }
        if (!aliases.length) continue;
        aliasesByAddress.set(key, aliases);
        for (const { hostnameKey } of aliases) {
            const existing = addressByHostname.get(hostnameKey);
            // A hostname can identify multiple numeric endpoints. Keep those endpoints distinct.
            addressByHostname.set(hostnameKey, existing === undefined || existing === key ? key : null);
        }
    }
    return { endpoints, aliasesByAddress, addressByHostname, endpointsByUsn };
};

const discoveryConnectionKey = (connection: NetworkConnection) => {
    const protocol = protocolIdPrefix(connection.protocol);
    const endpoint = protocol === "smb"
        ? smbRootEndpoint(connection.baseUrl)
        : connection.baseUrl.trim();
    return endpoint ? `${protocol}:${endpoint}` : null;
};

const toConnectionFromDiscovery = (
    connection: DiscoveredNetworkConnection,
    index: number,
): NetworkConnection | null => {
    const protocol = connection.protocol.trim().toLowerCase();
    if (protocol === "http-dlna" || protocol === "dlna") {
        const host = hostFromLocation(connection.location);
        return {
            id: createDlnaConnectionId(connection.usn || connection.location, index),
            label:
                connection.friendlyName?.trim() ||
                host ||
                connection.server?.split("/")[0]?.trim() ||
                `DLNA ${index + 1}`,
            protocol: "http-dlna",
            baseUrl: connection.location,
            username: "",
            password: "",
            defaultPath: "0",
        };
    }
    if (protocol === "smb" || protocol === "samba") {
        const endpoint = smbRootEndpoint(connection.location);
        if (!endpoint) return null;
        const host = hostFromLocation(connection.location);
        return {
            id: `smb-endpoint-${endpoint}`,
            label:
                connection.friendlyName?.trim() ||
                host ||
                connection.server?.split(".")[0]?.trim() ||
                `SMB ${index + 1}`,
            protocol: "smb",
            baseUrl: connection.location,
            username: "",
            password: "",
            defaultPath: "/",
        };
    }
    return null;
};

const cloneConnection = (connection: NetworkConnection): NetworkConnection => ({
    ...connection,
});

const matchesDiscoverySnapshot = (connection: NetworkConnection, snapshot: NetworkConnection) =>
    connection.id === snapshot.id &&
    connection.label === snapshot.label &&
    connection.protocol === snapshot.protocol &&
    connection.baseUrl === snapshot.baseUrl &&
    connection.username === snapshot.username &&
    connection.password === snapshot.password &&
    connection.defaultPath === snapshot.defaultPath &&
    connection.tlsCertificateDer === snapshot.tlsCertificateDer &&
    connection.smbUseExplicitCredentials === snapshot.smbUseExplicitCredentials;

const mockSeedConnections: NetworkConnection[] = [
    {
        id: "mock-webdav-studio",
        label: "Studio NAS",
        protocol: "webdav",
        baseUrl: "http://192.168.31.18:1900/dav",
        username: "media",
        password: "",
        defaultPath: "/Movies",
    },
    {
        id: "mock-webdav-living-room",
        label: "Living Room Box",
        protocol: "webdav",
        baseUrl: "http://192.168.31.25:8080/webdav",
        username: "guest",
        password: "",
        defaultPath: "/Video",
    },
    {
        id: "mock-smb-family-share",
        label: "Family Share",
        protocol: "smb",
        baseUrl: "smb://192.168.31.33/media",
        username: "feng",
        password: "",
        defaultPath: "/tv",
    },
];

const mockDiscoveredConnections: NetworkConnection[] = [
    {
        id: "mock-webdav-office-server",
        label: "Office Server",
        protocol: "webdav",
        baseUrl: "http://192.168.31.29:8080/dav",
        username: "admin",
        password: "",
        defaultPath: "/shared",
    },
    {
        id: "mock-webdav-bedroom-pc",
        label: "Bedroom PC",
        protocol: "webdav",
        baseUrl: "http://192.168.31.42:9012/dav",
        username: "soia",
        password: "",
        defaultPath: "/downloads",
    },
    {
        id: "mock-smb-family-share",
        label: "Family Share",
        protocol: "smb",
        baseUrl: "smb://192.168.31.33/media",
        username: "feng",
        password: "",
        defaultPath: "/tv",
    },
    {
        id: "mock-ftp-backup-box",
        label: "Backup FTP",
        protocol: "ftp",
        baseUrl: "ftp://192.168.31.50:21/archive",
        username: "backup",
        password: "",
        defaultPath: "/incoming",
    },
    {
        id: "mock-http-dlna-mediahub",
        label: "MediaHub DLNA",
        protocol: "http-dlna",
        baseUrl: "http://192.168.31.66:8200/MediaServer",
        username: "",
        password: "",
        defaultPath: "/ContentDirectory",
    },
];

const createDraftConnection = (protocol = "webdav"): NetworkConnection => ({
    id: createConnectionId(protocol),
    label: "WebDAV",
    protocol,
    baseUrl: "",
    username: "",
    password: "",
    defaultPath: "/",
});

export const useNetworkConnections = () => {
    const connections = ref<NetworkConnection[]>([]);
    const selectedConnectionId = ref("");
    const discoveryRevision = ref(0);
    const mockConnections = new WeakSet<NetworkConnection>();
    const isMockConnection = (connection: NetworkConnection) => mockConnections.has(toRaw(connection));
    const probeConnections = computed(() =>
        connections.value.filter((connection) => !isMockConnection(connection)),
    );
    const discoveryOrigins = new WeakMap<NetworkConnection, {
        snapshot: NetworkConnection;
        usn: string | null;
        smbAliases: SmbAlias[];
        currentSmbAliases: SmbAlias[];
    }>();
    const savingConnections = new WeakMap<NetworkConnection, number>();
    // Keep unresolved previews until a final snapshot can confirm or retire them, even if a scan fails.
    const provisionalSmbRows = new Map<string, { scanId: string; key: string; aliases: SmbAlias[] }>();
    let savedConnectionIds = new Set<string>();
    let activeDiscoveryScan: DiscoveryScan | null = null;
    let editingConnectionId: string | null = null;
    let discoveryEventUnlisten: UnlistenFn | null = null;
    let discoveryEventListenPromise: Promise<void> | null = null;
    let lastAddedOrder = 0;

    const rememberAddedOrders = (rows: NetworkConnection[]) => {
        for (const { addedOrder } of rows) {
            lastAddedOrder = Math.max(lastAddedOrder, addedOrder ?? 0);
        }
    };

    const nextAddedOrder = () => {
        lastAddedOrder = Math.max(Date.now(), lastAddedOrder + 1);
        return lastAddedOrder;
    };

    const cloneMockConnection = (template: NetworkConnection) => {
        const connection = cloneConnection(template);
        mockConnections.add(connection);
        return connection;
    };

    const selectedConnection = computed(() => {
        if (!selectedConnectionId.value) return null;
        return (
            connections.value.find(
                (connection) => connection.id === selectedConnectionId.value,
            ) ?? null
        );
    });

    const ensureSelection = () => {
        if (
            selectedConnectionId.value &&
            connections.value.some(
                (connection) => connection.id === selectedConnectionId.value,
            )
        ) {
            return;
        }
        selectedConnectionId.value = connections.value[0]?.id ?? "";
    };

    const unmodifiedDiscovery = (connection: NetworkConnection) => {
        const raw = toRaw(connection);
        if (connection.id === editingConnectionId || savingConnections.has(raw)) return null;
        const origin = discoveryOrigins.get(raw);
        return origin && matchesDiscoverySnapshot(connection, origin.snapshot) ? origin : null;
    };

    const setEditingConnectionId = (id: string | null) => {
        editingConnectionId = id;
    };

    const removeDiscoveryRows = (
        rows: NetworkConnection[],
        scan: DiscoveryScan,
        replacement?: NetworkConnection,
    ) => {
        if (!rows.length) return;
        const removedIds = new Set(rows.map((row) => row.id));
        for (const id of removedIds) {
            scan.updatedIds.delete(id);
            provisionalSmbRows.delete(id);
        }
        connections.value = connections.value.filter((row) => !removedIds.has(row.id));
        if (replacement && removedIds.has(selectedConnectionId.value)) {
            selectedConnectionId.value = replacement.id;
        }
        ensureSelection();
    };

    const rememberDeletedSmbAliases = (scan: DiscoveryScan, key: string, aliases: SmbAlias[]) => {
        for (const alias of aliases) {
            const identity = smbAliasIdentity(alias);
            const previous = scan.deletedSmbAliases.get(identity);
            if (previous) previous.add(key);
            else scan.deletedSmbAliases.set(identity, new Set([key]));
        }
    };

    const mergeDiscoveredConnection = (
        discoveredConnection: DiscoveredNetworkConnection,
        scan: DiscoveryScan,
        finalSmb?: SmbDiscoverySnapshot,
    ) => {
        const mapped = toConnectionFromDiscovery(discoveredConnection, connections.value.length);
        if (!mapped) return;
        const key = discoveryConnectionKey(mapped);
        if (!key) return;

        const isSmb = mapped.protocol === "smb";
        const fallback = isSmb ? smbHostnameFallback(discoveredConnection) : undefined;
        // A proven hostname alias is handled with its numeric result so it cannot overwrite it.
        if (isSmb && finalSmb?.addressByHostname.get(key)) return;
        const verifiedAliases = isSmb ? finalSmb?.aliasesByAddress.get(key) ?? [] : [];
        const uniqueAliases = verifiedAliases.filter((alias) => finalSmb?.addressByHostname.get(alias.hostnameKey) === key);
        const matchingKeys = new Set([key, ...uniqueAliases.map((alias) => alias.hostnameKey)]);
        const matches = connections.value.filter((row) => matchingKeys.has(discoveryConnectionKey(row) ?? ""));
        const deletedEndpoint = [...matchingKeys].some((match) => scan.deletedKeys.has(match));
        const deletedFallback = fallback && scan.deletedSmbAliases.has(smbAliasIdentity(fallback));
        const deletedReplacement = uniqueAliases.some((alias) => {
            const deletedKeys = scan.deletedSmbAliases.get(smbAliasIdentity(alias));
            return deletedKeys && [...deletedKeys].some((deletedKey) => !finalSmb?.endpoints.has(deletedKey));
        });
        if (deletedEndpoint || deletedFallback || deletedReplacement) {
            removeDiscoveryRows(matches.filter(unmodifiedDiscovery), scan);
            return;
        }

        const realMatches = matches.filter((row) => !isMockConnection(row));
        const replaceableMocks = matches.filter((row) =>
            isMockConnection(row) && row.id !== editingConnectionId && !savingConnections.has(toRaw(row)),
        );
        let continuations: NetworkConnection[] = [];
        if (finalSmb && (uniqueAliases.length || (fallback && !finalSmb.addressByHostname.has(key)))) {
            const identities = new Set((fallback ? [fallback] : uniqueAliases).map(smbAliasIdentity));
            continuations = connections.value.filter((row) => {
                const rowKey = discoveryConnectionKey(row);
                if (!rowKey || matchingKeys.has(rowKey) || finalSmb.endpoints.has(rowKey)) return false;
                if (fallback) {
                    const previous = parseSmbRootEndpoint(row.baseUrl);
                    if (!previous || !isIpAddress(previous.host)) return false;
                }
                return unmodifiedDiscovery(row)?.smbAliases.some((alias) => identities.has(smbAliasIdentity(alias)));
            });
            // A hostname-only reply cannot choose between several previously observed addresses.
            if (fallback && continuations.length > 1) continuations = [];
        }
        const continuation = continuations.find((row) => row.id === selectedConnectionId.value) ?? continuations[0];
        let existing: NetworkConnection | undefined =
            realMatches.find((connection) => !unmodifiedDiscovery(connection)) ?? continuation ?? realMatches[0];
        if (!existing && mapped.protocol === "http-dlna" && discoveredConnection.usn) {
            existing = connections.value.find((connection) => {
                const origin = discoveryOrigins.get(toRaw(connection));
                return origin?.snapshot.protocol === mapped.protocol &&
                    origin.usn === discoveredConnection.usn;
            });
        }
        const rememberLiveSmb = (row: NetworkConnection) => {
            if (finalSmb || !isSmb) return;
            const aliases = verifiedSmbAliases(discoveredConnection);
            const previous = provisionalSmbRows.get(row.id);
            provisionalSmbRows.set(row.id, {
                scanId: scan.id,
                key,
                aliases: !aliases.length && previous?.scanId === scan.id && previous.key === key
                    ? previous.aliases
                    : aliases,
            });
        };
        if (existing) {
            const origin = unmodifiedDiscovery(existing);
            const duplicates = [...realMatches, ...continuations].filter((row) => row !== existing && unmodifiedDiscovery(row));
            removeDiscoveryRows([...duplicates, ...replaceableMocks], scan, existing);
            if (!origin) return;
            if (isSmb && finalSmb) origin.currentSmbAliases = verifiedAliases;
            if (verifiedAliases.length) origin.smbAliases = verifiedAliases;
            const existingKey = discoveryConnectionKey(existing);
            const replaceSmbEndpoint = finalSmb && existingKey !== key;
            const baseUrl = !isSmb || replaceSmbEndpoint
                ? mapped.baseUrl
                : existing.baseUrl;
            const changed = existing.baseUrl !== baseUrl || existing.label !== mapped.label;
            if (changed) {
                existing.baseUrl = baseUrl;
                existing.label = mapped.label;
                origin.snapshot = cloneConnection(existing);
            }
            rememberLiveSmb(existing);
            return changed ? existing.id : undefined;
        }

        const baseId = mapped.id;
        const usedIds = new Set(connections.value.map((connection) => connection.id));
        for (let suffix = 2; usedIds.has(mapped.id); suffix += 1) {
            mapped.id = `${baseId}-${suffix}`;
        }
        mapped.addedOrder = nextAddedOrder();
        discoveryOrigins.set(mapped, {
            snapshot: cloneConnection(mapped),
            usn: discoveredConnection.usn,
            smbAliases: verifiedAliases,
            currentSmbAliases: verifiedAliases,
        });
        rememberLiveSmb(mapped);
        connections.value = [...connections.value, mapped];
        removeDiscoveryRows(replaceableMocks, scan, mapped);
        ensureSelection();
        return mapped.id;
    };

    const reconcileFinalDiscovery = (devices: DiscoveredNetworkConnection[], scan: DiscoveryScan) => {
        const smb = collectSmbDiscoverySnapshot(devices);
        for (const device of devices) {
            const id = mergeDiscoveredConnection(device, scan, smb);
            if (id) scan.updatedIds.add(id);
        }

        // Final discovery can omit an earlier live result, including one from a superseded scan.
        const staleRows = connections.value.filter((row) => {
            const liveKey = provisionalSmbRows.get(row.id)?.key;
            return liveKey && !smb.endpoints.has(liveKey) &&
                discoveryConnectionKey(row) === liveKey && unmodifiedDiscovery(row);
        });
        const staleSelection = staleRows.find((row) => row.id === selectedConnectionId.value);
        const replacementAliases = staleSelection
            ? provisionalSmbRows.get(staleSelection.id)?.aliases ?? []
            : [];
        const replacements = new Set(replacementAliases.flatMap(({ usn }) => [...(smb.endpointsByUsn.get(usn) ?? [])]));
        const [replacementKey] = replacements.size === 1 ? replacements : [];
        const replacement = replacementKey ? connections.value.find((row) => {
            const rowKey = discoveryConnectionKey(row);
            return rowKey === replacementKey || (rowKey && smb.addressByHostname.get(rowKey) === replacementKey);
        }) : undefined;
        removeDiscoveryRows(staleRows, scan, replacement);

        const rows = new Map(connections.value.map((row) => [row.id, row]));
        for (const [id, preview] of provisionalSmbRows) {
            const row = rows.get(id);
            if (!row || discoveryConnectionKey(row) !== preview.key || smb.endpoints.has(preview.key)) {
                provisionalSmbRows.delete(id);
            }
        }
    };

    const ensureDiscoveryEventListener = async () => {
        if (discoveryEventUnlisten) return;
        if (discoveryEventListenPromise) {
            await discoveryEventListenPromise;
            return;
        }

        discoveryEventListenPromise = listen<NetworkDiscoveryFoundPayload>(
            "network-discovery-found",
            (event) => {
                const scan = activeDiscoveryScan;
                if (!scan || event.payload.scanId !== scan.id) return;
                const connectionId = mergeDiscoveredConnection(
                    event.payload.connection,
                    scan,
                );
                if (connectionId) scan.updatedIds.add(connectionId);
            },
        ).then((unlisten) => {
            discoveryEventUnlisten = unlisten;
        });

        await discoveryEventListenPromise;
    };

    const loadConnections = async () => {
        const loaded = await invoke<NetworkConnection[]>(
            "list_network_connections",
        );
        rememberAddedOrders(loaded);
        savedConnectionIds = new Set(loaded.map((connection) => connection.id));
        connections.value =
            loaded.length > 0
                ? loaded
                : shouldUseMockConnections
                  ? mockSeedConnections.map(cloneMockConnection)
                  : [];
        ensureSelection();
    };

    const applySavedConnections = (saved: NetworkConnection[], removedId?: string) => {
        rememberAddedOrders(saved);
        const savedById = new Map(saved.map((connection) => [connection.id, connection]));
        const retained: NetworkConnection[] = [];
        for (const connection of connections.value) {
            const replacement = savedById.get(connection.id);
            if (replacement) {
                retained.push(replacement);
                savedById.delete(connection.id);
            } else if (connection.id !== removedId && !savedConnectionIds.has(connection.id)) {
                retained.push(connection);
            }
        }
        savedConnectionIds = new Set(saved.map((connection) => connection.id));
        connections.value = [...retained, ...savedById.values()];
        ensureSelection();
    };

    const saveSelectedConnection = async (updated?: NetworkConnection) => {
        const connection = updated
            ? connections.value.find((row) => row.id === updated.id)
            : selectedConnection.value;
        const draft = updated ?? connection;
        if (!draft) return;
        const raw = connection ? toRaw(connection) : null;
        if (raw) savingConnections.set(raw, (savingConnections.get(raw) ?? 0) + 1);
        try {
            const generatedId = normalizeGeneratedConnectionIdForProtocol(draft.id, draft.protocol);
            const sameSavedProtocol = connection && savedConnectionIds.has(connection.id) &&
                protocolIdPrefix(connection.protocol) === protocolIdPrefix(draft.protocol);
            const id = sameSavedProtocol || savedConnectionIds.has(generatedId) ? draft.id : generatedId;
            const addedOrder = draft.addedOrder ?? connection?.addedOrder ?? nextAddedOrder();
            let saved = await invoke<NetworkConnection[]>("save_network_connection", {
                connection: { ...draft, id, addedOrder },
            });
            if (connection && connection.id !== id) {
                saved = await invoke<NetworkConnection[]>("delete_network_connection", {
                    connectionId: connection.id,
                });
                if (selectedConnectionId.value === connection.id) selectedConnectionId.value = id;
            }
            if (raw && connection) {
                discoveryOrigins.delete(raw);
                provisionalSmbRows.delete(connection.id);
            } else {
                selectedConnectionId.value = id;
            }
            applySavedConnections(saved, connection?.id === id ? undefined : connection?.id);
        } finally {
            if (raw) {
                const remaining = (savingConnections.get(raw) ?? 1) - 1;
                if (remaining) savingConnections.set(raw, remaining);
                else savingConnections.delete(raw);
            }
        }
    };

    const deleteSelectedConnection = async () => {
        const connection = selectedConnection.value;
        if (!connection) return;
        const key = discoveryConnectionKey(connection);
        const scan = activeDiscoveryScan;
        const verifiedAliases = unmodifiedDiscovery(connection)?.currentSmbAliases ?? [];
        const preview = provisionalSmbRows.get(connection.id);
        const aliases = preview?.key === key && preview.scanId === scan?.id ? preview.aliases : verifiedAliases;
        const saved = await invoke<NetworkConnection[]>("delete_network_connection", {
            connectionId: connection.id,
        });
        if (key && activeDiscoveryScan) {
            activeDiscoveryScan.deletedKeys.add(key);
            if (activeDiscoveryScan === scan) rememberDeletedSmbAliases(activeDiscoveryScan, key, aliases);
        }
        provisionalSmbRows.delete(connection.id);
        applySavedConnections(saved, connection.id);
    };

    const addMockDiscoveryResults = () => {
        const existingIds = new Set(connections.value.map((connection) => connection.id));
        const existingKeys = new Set(connections.value.map(discoveryConnectionKey));
        const discovered = mockDiscoveredConnections
            .filter((connection) => {
                const key = discoveryConnectionKey(connection);
                return !existingIds.has(connection.id) && (!key || !existingKeys.has(key));
            })
            .map((connection) => cloneMockConnection({ ...connection, addedOrder: nextAddedOrder() }));
        if (!discovered.length) return 0;
        connections.value = [...connections.value, ...discovered];
        ensureSelection();
        return discovered.length;
    };

    const discoverConnections = async () => {
        const scan: DiscoveryScan = {
            id: `${Date.now()}-${Math.random().toString(36).slice(2)}`,
            updatedIds: new Set<string>(),
            deletedKeys: new Set<string>(),
            deletedSmbAliases: new Map(),
        };
        activeDiscoveryScan = scan;
        try {
            await ensureDiscoveryEventListener();
            if (activeDiscoveryScan !== scan) return 0;
            const discoveredConnections = await invoke<DiscoveredNetworkConnection[]>(
                "discover_network_connections",
                {
                    payload: {
                        protocol: "all",
                        scanId: scan.id,
                    },
                },
            );
            if (activeDiscoveryScan !== scan) return 0;
            reconcileFinalDiscovery(discoveredConnections, scan);
            return scan.updatedIds.size;
        } catch (error) {
            if (activeDiscoveryScan !== scan) return 0;
            if (!shouldUseMockConnections) throw error;
            return addMockDiscoveryResults();
        } finally {
            if (activeDiscoveryScan === scan) {
                activeDiscoveryScan = null;
                // Publish completion in the same tick as the final connection changes.
                discoveryRevision.value += 1;
            }
        }
    };

    return {
        connections,
        probeConnections,
        discoveryRevision,
        selectedConnectionId,
        selectedConnection,
        setEditingConnectionId,
        loadConnections,
        createConnection: createDraftConnection,
        saveSelectedConnection,
        deleteSelectedConnection,
        discoverConnections,
    };
};
