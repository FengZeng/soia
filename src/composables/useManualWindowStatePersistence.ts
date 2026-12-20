import { onBeforeUnmount, type Ref } from "vue";
import { invoke } from "@tauri-apps/api/core";
import {
    availableMonitors,
    currentMonitor,
    getCurrentWindow,
    LogicalPosition,
    LogicalSize,
    PhysicalPosition,
    PhysicalSize,
    type Window,
} from "@tauri-apps/api/window";
import { loadUiState, saveUiState } from "./useUiStateStore";
import {
    fitWindowToWorkArea,
    hasReachableHeader,
    inferWindowsScale,
    windowWorkArea,
    type WorkArea,
} from "../utils/windowPlacement";

type ManualWindowState = {
    width?: number;
    height?: number;
    x?: number;
    y?: number;
    scaleFactor?: number;
    isMaximized?: boolean;
};

type StoredWindowUiState = {
    windowState?: ManualWindowState;
};

type ManualWindowStatePersistenceOptions = {
    isLoading: Ref<boolean>;
    isPlaybackActive: Ref<boolean>;
    isFileLoaded: () => boolean;
};

const normalizeDimension = (value: unknown): number | undefined => {
    if (typeof value !== "number" || !Number.isFinite(value)) return undefined;
    // A logical pixel can become a fractional number of device pixels.
    // Round back to the nearest logical pixel to avoid shrinking on reload.
    const rounded = Math.round(value);
    return rounded > 0 ? rounded : undefined;
};

const normalizePersistedWindowState = (
    value: unknown,
): ManualWindowState | null => {
    if (!value || typeof value !== "object") return null;
    const candidate = value as ManualWindowState;
    const width = normalizeDimension(candidate.width);
    const height = normalizeDimension(candidate.height);
    const x =
        typeof candidate.x === "number" && Number.isFinite(candidate.x)
            ? Math.round(candidate.x)
            : undefined;
    const y =
        typeof candidate.y === "number" && Number.isFinite(candidate.y)
            ? Math.round(candidate.y)
            : undefined;
    const isMaximized =
        typeof candidate.isMaximized === "boolean"
            ? candidate.isMaximized
            : undefined;
    if (
        width === undefined &&
        height === undefined &&
        x === undefined &&
        y === undefined &&
        isMaximized === undefined
    ) {
        return null;
    }
    return {
        width,
        height,
        x,
        y,
        scaleFactor: typeof candidate.scaleFactor === "number" &&
            Number.isFinite(candidate.scaleFactor) && candidate.scaleFactor > 0
            ? candidate.scaleFactor
            : undefined,
        isMaximized,
    };
};

const userAgent = typeof navigator === "undefined" ? "" : navigator.userAgent;
const isMacOS = /mac|darwin/i.test(userAgent);
const isLinux = /\blinux\b/i.test(userAgent) && !/android/i.test(userAgent);
const logicalPositions = isMacOS || isLinux;

type MacWorkArea = Omit<WorkArea, "scale"> & { scaleFactor: number };

const placementScreens = async () => {
    if (isMacOS) {
        // Tauri 2.10 reports the reduced height without the menu bar's Y inset.
        // AppKit supplies the complete visible frame in logical points.
        const screens = await invoke<MacWorkArea[]>("macos_window_work_areas").catch(() => null);
        if (screens?.length) {
            return {
                areas: screens.map(screen => ({ ...screen, scale: 1 })),
                scales: screens.map(screen => screen.scaleFactor),
                monitors: [],
            };
        }
    }
    const monitors = await availableMonitors();
    return {
        areas: monitors.map(monitor => windowWorkArea(monitor, logicalPositions)),
        scales: monitors.map(monitor => monitor.scaleFactor),
        monitors,
    };
};

const readWindowGeometry = async (currentWindow: Window) => {
    const [scale, inner, outer] = await Promise.all([
        currentWindow.scaleFactor(),
        currentWindow.innerSize(),
        currentWindow.outerSize(),
    ]);
    if (!(scale > 0 && inner.width > 0 && inner.height > 0)) return null;
    // GTK's cached outer size can still be uninitialized at startup.
    // The Linux main window is always undecorated.
    const frame = {
        width: isLinux ? 0 : Math.max(0, outer.width - inner.width) / scale,
        height: isLinux ? 0 : Math.max(0, outer.height - inner.height) / scale,
    };
    return {
        scale,
        frame,
        inner: { width: inner.width / scale, height: inner.height / scale },
    };
};

const restoreWindowBounds = async (
    currentWindow: Window,
    saved: ManualWindowState,
    isCurrent: () => boolean,
) => {
    const { x, y, width, height } = saved;
    const requested = width && height ? new LogicalSize(width, height) : null;
    if (x === undefined || y === undefined) {
        if (requested && isCurrent()) await currentWindow.setSize(requested);
        return;
    }

    // Measure the frame before resizing. On GTK and Cocoa the new size
    // need not be observable when setSize resolves.
    const [geometry, screens] = await Promise.all([
        readWindowGeometry(currentWindow).catch(() => null),
        placementScreens().catch(() => null),
    ]);
    if (!isCurrent()) return;
    if (!geometry || !screens?.areas.length) {
        if (requested) await currentWindow.setSize(requested);
        return;
    }

    const size = requested ?? new LogicalSize(geometry.inner);
    const { areas, monitors } = screens;
    const physical = new PhysicalPosition(x, y);
    const mixedDpi = !logicalPositions && areas.some(area => area.scale !== geometry.scale);
    const inferredScale = mixedDpi ? inferWindowsScale(
        physical, size, geometry.frame, areas, monitors, saved.scaleFactor ?? geometry.scale,
    ) : undefined;
    // Legacy files have no scale. Prefer the old interpretation, then try
    // the other attached displays if that would leave the window unreachable.
    const scales = saved.scaleFactor
        ? [saved.scaleFactor]
        : [geometry.scale, ...screens.scales];
    const candidates = logicalPositions
        ? scales.map(scale => physical.toLogical(scale))
        : [physical];
    const position = inferredScale !== undefined
        ? physical
        : candidates.find(point => hasReachableHeader(point, size, geometry.frame, areas));

    let recoveryFrame = geometry.frame;
    if (position) {
        // Windows chooses the monitor from the physical bounds at move time.
        // At the startup DPI the window may never reach the target display.
        const needsPhysicalSize = inferredScale !== undefined && inferredScale !== geometry.scale;
        if (needsPhysicalSize) {
            await currentWindow.setSize(new PhysicalSize(
                Math.round(size.width * inferredScale),
                Math.round(size.height * inferredScale),
            ));
        } else if (requested) {
            await currentWindow.setSize(requested);
        }
        if (!isCurrent()) return;
        await currentWindow.setPosition(position);
        if (!mixedDpi || !isCurrent()) return;

        // Undo any native DPI adjustment or incorrect prediction using the
        // original logical size at the actual destination DPI.
        const actualScale = await currentWindow.scaleFactor();
        if (!isCurrent()) return;
        if (needsPhysicalSize || actualScale !== geometry.scale) {
            await currentWindow.setSize(size);
            if (!isCurrent()) return;
            await currentWindow.setPosition(position);
        }
        const [actual, origin] = await Promise.all([
            readWindowGeometry(currentWindow),
            currentWindow.outerPosition(),
        ]);
        if (!actual || !isCurrent()) return;
        if (hasReachableHeader(origin, actual.inner, actual.frame, areas, actual.scale)) return;
        recoveryFrame = actual.frame;
    }

    const monitor = await currentMonitor().catch(() => null);
    if (!isCurrent()) return;
    const area = monitor ? windowWorkArea(monitor, logicalPositions) : areas[0];
    const fit = fitWindowToWorkArea(size, recoveryFrame, area);
    if (requested || fit.width !== size.width || fit.height !== size.height) {
        await currentWindow.setSize(new LogicalSize(fit.width, fit.height));
    }
    if (!isCurrent()) return;
    if (isMacOS) {
        // AppKit knows the precise menu bar and Dock insets.
        await currentWindow.center();
    } else {
        await currentWindow.setPosition(logicalPositions
            ? new LogicalPosition(fit.x, fit.y)
            : new PhysicalPosition(fit.x, fit.y));
    }
};

export const useManualWindowStatePersistence = ({
    isLoading,
    isPlaybackActive,
    isFileLoaded,
}: ManualWindowStatePersistenceOptions) => {
    let persistManualWindowTimer: number | null = null;

    const shouldPersistManualWindow = async (currentWindow: Window) => {
        if (isLoading.value) return false;
        if (isPlaybackActive.value) return false;
        if (isFileLoaded()) return false;
        const [isFullscreen, isMinimized] = await Promise.all([
            currentWindow.isFullscreen().catch(() => true),
            currentWindow.isMinimized().catch(() => true),
        ]);
        return !isFullscreen && !isMinimized;
    };

    const persistCurrentManualWindow = async () => {
        const currentWindow = getCurrentWindow();
        if (!(await shouldPersistManualWindow(currentWindow))) return;

        const isMaximized = await currentWindow.isMaximized().catch(() => false);
        const nextState: ManualWindowState = {
            isMaximized,
        };

        if (!isMaximized) {
            const [scale, innerSize, outerPosition] = await Promise.all([
                currentWindow.scaleFactor().catch(() => null),
                currentWindow.innerSize().catch(() => null),
                currentWindow.outerPosition().catch(() => null),
            ]);
            if (!scale || !innerSize || !outerPosition) return;
            const width = normalizeDimension(innerSize.width / scale);
            const height = normalizeDimension(innerSize.height / scale);
            if (!width || !height) return;
            nextState.scaleFactor = scale;
            nextState.width = width;
            nextState.height = height;
            nextState.x = Math.round(outerPosition.x);
            nextState.y = Math.round(outerPosition.y);
        }

        // Minimizing during the async reads can return off-screen coordinates.
        if (!(await shouldPersistManualWindow(currentWindow))) return;
        await saveUiState({
            windowState: nextState,
        });
    };

    const restorePersistedManualWindow = async (isCurrent = () => true) => {
        const currentWindow = getCurrentWindow();
        const stored = await loadUiState<StoredWindowUiState>();
        const persisted = normalizePersistedWindowState(stored?.windowState);
        if (!persisted || !isCurrent()) return;

        const isFullscreen = await currentWindow.isFullscreen().catch(() => false);
        if (isFullscreen || !isCurrent()) return;

        const isMaximized = await currentWindow.isMaximized().catch(() => false);
        if (isMaximized && !persisted.isMaximized && isCurrent()) {
            await currentWindow.unmaximize().catch(() => {});
        }

        if (isCurrent()) await restoreWindowBounds(currentWindow, persisted, isCurrent);

        if (persisted.isMaximized && isCurrent()) {
            await currentWindow.maximize().catch(() => {});
        }
    };

    const clearPersistManualWindowTimer = () => {
        if (persistManualWindowTimer === null) return;
        window.clearTimeout(persistManualWindowTimer);
        persistManualWindowTimer = null;
    };

    const schedulePersistManualWindow = () => {
        clearPersistManualWindowTimer();
        persistManualWindowTimer = window.setTimeout(() => {
            persistManualWindowTimer = null;
            void persistCurrentManualWindow();
        }, 220);
    };

    const persistBeforeUnload = () => {
        clearPersistManualWindowTimer();
        void persistCurrentManualWindow();
    };

    onBeforeUnmount(() => {
        clearPersistManualWindowTimer();
    });

    return {
        persistCurrentManualWindow,
        restorePersistedManualWindow,
        schedulePersistManualWindow,
        clearPersistManualWindowTimer,
        persistBeforeUnload,
    };
};
