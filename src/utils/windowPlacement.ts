import type { Monitor } from "@tauri-apps/api/window";

type Point = { x: number; y: number };
type Size = { width: number; height: number };
export type WorkArea = Point & Size & { scale: number };

// Windows uses a physical virtual desktop. Cocoa and GTK expose each
// monitor's origin multiplied by that monitor's own scale factor.
export const windowWorkArea = (monitor: Monitor, logical: boolean): WorkArea => {
  const { position, size } = monitor.workArea ?? monitor;
  const divisor = logical ? monitor.scaleFactor : 1;
  return {
    x: position.x / divisor,
    y: position.y / divisor,
    width: size.width / divisor,
    height: size.height / divisor,
    scale: logical ? 1 : monitor.scaleFactor,
  };
};

// Require a usable part of the top bar on one screen. A resize border
// or a few pixels behind the taskbar cannot be used to drag the window.
const MIN_VISIBLE_WIDTH = 64;
const MIN_VISIBLE_HEIGHT = 32;
const TOP_BAR_HEIGHT = 48;

export const hasReachableHeader = (
  position: Point,
  inner: Size,
  frame: Size,
  areas: WorkArea[],
  windowScale?: number,
) => areas.some((area) => {
  const scale = windowScale ?? area.scale;
  const left = position.x + frame.width * scale / 2;
  const right = left + inner.width * scale;
  const bottom = position.y + Math.min(inner.height, TOP_BAR_HEIGHT) * scale;
  const visibleWidth = Math.min(right, area.x + area.width) - Math.max(left, area.x);
  const visibleHeight = Math.min(bottom, area.y + area.height) - Math.max(position.y, area.y);
  return visibleWidth >= Math.min(inner.width, MIN_VISIBLE_WIDTH) * scale &&
    visibleHeight >= Math.min(inner.height, MIN_VISIBLE_HEIGHT) * scale;
});

// A Windows window uses one DPI even when its header is on another display.
// More than one scale can produce a valid placement. Try the saved DPI
// first, but only accept it if the resulting window still belongs there.
export const inferWindowsScale = (
  position: Point,
  inner: Size,
  frame: Size,
  areas: WorkArea[],
  monitors: Monitor[],
  preferredScale: number,
): number | undefined => {
  const scales = new Set([preferredScale, ...monitors.map(monitor => monitor.scaleFactor)]);
  for (const scale of scales) {
    if (!monitors.some(monitor => monitor.scaleFactor === scale)) continue;
    if (!hasReachableHeader(position, inner, frame, areas, scale)) continue;
    // Monitor ownership uses the full outer rectangle, including the frame.
    const right = position.x + Math.round((inner.width + frame.width) * scale);
    const bottom = position.y + Math.round((inner.height + frame.height) * scale);
    const overlaps = monitors.map(({ position: origin, size }) => {
      const width = Math.min(right, origin.x + size.width) - Math.max(position.x, origin.x);
      const height = Math.min(bottom, origin.y + size.height) - Math.max(position.y, origin.y);
      return Math.max(0, width) * Math.max(0, height);
    });
    const largest = Math.max(...overlaps);
    if (largest > 0 && monitors.some((monitor, index) =>
      monitor.scaleFactor === scale && overlaps[index] === largest)) return scale;
  }
  return undefined;
};

// Only shrink on recovery. A deliberately spanning window keeps its size.
export const fitWindowToWorkArea = (inner: Size, frame: Size, area: WorkArea) => {
  const { scale } = area;
  const width = Math.max(1, Math.min(inner.width, Math.floor(area.width / scale - frame.width)));
  const height = Math.max(1, Math.min(inner.height, Math.floor(area.height / scale - frame.height)));
  return {
    width,
    height,
    x: Math.round(area.x + (area.width - (width + frame.width) * scale) / 2),
    y: Math.round(area.y + (area.height - (height + frame.height) * scale) / 2),
  };
};
