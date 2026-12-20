import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize } from "@tauri-apps/api/window";
import ts from "typescript";
import { ref } from "vue";

const compile = (file: string) => {
  const source = readFileSync(new URL(`../src/${file}.ts`, import.meta.url), "utf8");
  const { outputText } = ts.transpileModule(source, {
    compilerOptions: { target: ts.ScriptTarget.ES2020, module: ts.ModuleKind.CommonJS },
  });
  return new Function("require", "exports", "navigator", outputText);
};
const placement = compile("utils/windowPlacement");
const persistence = compile("composables/useManualWindowStatePersistence");

const monitor = (x: number, y: number, scaleFactor = 1, width = 1920, height = 1080) => {
  const position = new PhysicalPosition(x, y);
  const size = new PhysicalSize(width, height);
  return { position, size, workArea: { position, size }, scaleFactor };
};
type Screen = ReturnType<typeof monitor>;
const primary = monitor(0, 0, 2);

// Windows selects a display based on the physical rectangle at move time.
const monitorByOverlap = (screens: Screen[]) => (position: PhysicalPosition, size: PhysicalSize) => {
  const overlap = (screen: Screen) => {
    const left = Math.max(position.x, screen.position.x);
    const top = Math.max(position.y, screen.position.y);
    const right = Math.min(position.x + size.width, screen.position.x + screen.size.width);
    const bottom = Math.min(position.y + size.height, screen.position.y + screen.size.height);
    return Math.max(0, right - left) * Math.max(0, bottom - top);
  };
  return screens.reduce((best, screen) => overlap(screen) > overlap(best) ? screen : best);
};

const fixture = (options: {
  minimized?: boolean;
  maximized?: boolean;
  windowState?: object;
  userAgent?: string;
  start?: Screen;
  destination?: Screen | ReturnType<typeof monitorByOverlap>;
  frame?: [number, number];
  availableMonitors?: () => Promise<Screen[]>;
  macWorkAreas?: { x: number; y: number; width: number; height: number; scaleFactor: number }[];
} = {}) => {
  const saves: { windowState: object }[] = [];
  const actions: unknown[] = [];
  const bounds = {
    monitor: options.start ?? primary,
    position: new PhysicalPosition(100, 80),
    size: new PhysicalSize(1280, 720),
  };
  const [frameW, frameH] = options.frame ?? [0, 0];
  const currentWindow = {
    isFullscreen: async () => false,
    isMinimized: async () => options.minimized ?? false,
    isMaximized: async () => options.maximized ?? false,
    scaleFactor: async () => bounds.monitor.scaleFactor,
    innerSize: async () => bounds.size,
    outerSize: async () => new PhysicalSize(bounds.size.width + frameW, bounds.size.height + frameH),
    outerPosition: async () => bounds.position,
    setSize: async (value: LogicalSize | PhysicalSize) => {
      if (value instanceof PhysicalSize) {
        assert.ok(Number.isInteger(value.width) && Number.isInteger(value.height));
      }
      const physical = value instanceof PhysicalSize ? value : value.toPhysical(bounds.monitor.scaleFactor);
      bounds.size = new PhysicalSize(Math.round(physical.width), Math.round(physical.height));
      actions.push(value);
    },
    setPosition: async (value: PhysicalPosition | LogicalPosition) => {
      const from = bounds.monitor.scaleFactor;
      if (typeof options.destination === "function") {
        const point = value instanceof PhysicalPosition ? value : value.toPhysical(from);
        const outer = new PhysicalSize(bounds.size.width + frameW, bounds.size.height + frameH);
        bounds.monitor = options.destination(point, outer);
      } else if (options.destination) {
        bounds.monitor = options.destination;
      }
      const to = bounds.monitor.scaleFactor;
      const logical = value instanceof LogicalPosition ? value : value.toLogical(from);
      // Cocoa and GTK preserve logical dimensions. Windows may retain the previous
      // physical size until the application resizes at the new DPI.
      if (/Macintosh|Linux/.test(options.userAgent ?? "")) {
        bounds.position = logical.toPhysical(to);
        bounds.size = bounds.size.toLogical(from).toPhysical(to);
      } else {
        bounds.position = logical.toPhysical(from);
        if (from !== to) bounds.position.x += 12; // Native DPI change nudged the frame.
      }
      actions.push(value);
    },
    center: async () => { actions.push("center"); },
    maximize: async () => { actions.push("maximize"); },
  };
  const imports: Record<string, unknown> = {
    vue: { onBeforeUnmount() {} },
    "@tauri-apps/api/core": {
      invoke: async (command: string) => {
        assert.equal(command, "macos_window_work_areas");
        if (!options.macWorkAreas) throw new Error("AppKit unavailable");
        return options.macWorkAreas;
      },
    },
    "@tauri-apps/api/window": {
      LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize,
      getCurrentWindow: () => currentWindow,
      currentMonitor: async () => bounds.monitor,
      availableMonitors: options.availableMonitors ?? (async () => [bounds.monitor]),
    },
    "./useUiStateStore": {
      loadUiState: async () => ({ windowState: options.windowState }),
      saveUiState: async (state: { windowState: object }) => { saves.push(state); },
    },
  };
  const load = (script: ReturnType<typeof compile>) => {
    const exports = {};
    script((name: string) => imports[name], exports, { userAgent: options.userAgent ?? "Windows NT 10.0" });
    return exports;
  };
  imports["../utils/windowPlacement"] = load(placement);
  const { useManualWindowStatePersistence } = load(persistence) as typeof import("../src/composables/useManualWindowStatePersistence.ts");
  const api = useManualWindowStatePersistence({
    isLoading: ref(false), isPlaybackActive: ref(false), isFileLoaded: () => false,
  });
  return { ...api, currentWindow, bounds, saves, actions };
};

test("minimizing a normal or maximized window preserves the previous saved state", async () => {
  for (const maximized of [false, true]) {
    const f = fixture({ minimized: true, maximized });
    await f.persistCurrentManualWindow();
    assert.deepEqual(f.saves, []);
  }
});

test("minimizing during a pending position read cancels the save", async () => {
  const f = fixture();
  f.currentWindow.outerPosition = async () => {
    f.currentWindow.isMinimized = async () => true;
    return new PhysicalPosition(-32000, -32000);
  };
  await f.persistCurrentManualWindow();
  assert.deepEqual(f.saves, []);
});

test("normal windows save logical dimensions and physical position, maximized windows save only the flag", async () => {
  const normal = fixture();
  await normal.persistCurrentManualWindow();
  assert.deepEqual(normal.saves, [{ windowState: {
    width: 640, height: 360, x: 100, y: 80, scaleFactor: 2, isMaximized: false,
  } }]);
  const maximized = fixture({ maximized: true });
  await maximized.persistCurrentManualWindow();
  assert.deepEqual(maximized.saves, [{ windowState: { isMaximized: true } }]);
});

test("125% to 150% restores and saves the same logical size, keeping physical Windows coordinates", async () => {
  const start = monitor(0, 0, 1.25);
  const destination = monitor(1920, -240, 1.5, 2560, 1440);
  const windowState = { x: 2175, y: -100, width: 805, height: 481, scaleFactor: 1.5, isMaximized: false };
  const f = fixture({
    start, destination, windowState,
    availableMonitors: async () => [start, destination],
  });
  await f.restorePersistedManualWindow();
  assert.deepEqual(f.bounds.position, new PhysicalPosition(2175, -100));
  assert.deepEqual(f.bounds.size, new PhysicalSize(1208, 722));
  await f.persistCurrentManualWindow();
  assert.deepEqual(f.saves, [{ windowState }]);

  const back = fixture({
    start: destination, destination: start,
    availableMonitors: async () => [start, destination],
    windowState: { ...windowState, x: 100, y: 80, scaleFactor: 1.25 },
  });
  await back.restorePersistedManualWindow();
  assert.deepEqual(back.bounds.size, new PhysicalSize(1006, 601));
  await back.persistCurrentManualWindow();
  assert.deepEqual(back.saves[0].windowState, { ...windowState, x: 100, y: 80, scaleFactor: 1.25 });
});

test("legacy minimized coordinates without saved dimensions are centered on startup", async () => {
  const f = fixture({ windowState: { x: -32000, y: -32000, isMaximized: false } });
  await f.restorePersistedManualWindow();
  assert.deepEqual(f.bounds.position, new PhysicalPosition(320, 180));
});

test("windows left of, above or straddling the primary display retain negative coordinates at mixed DPI", async () => {
  for (const [x, y] of [[-1750, 80], [100, -980], [-600, 80]]) {
    const f = fixture({
      windowState: { x, y },
      availableMonitors: async () => [primary, monitor(-1920, 0), monitor(0, -1080, 1.5)],
    });
    await f.restorePersistedManualWindow();
    assert.deepEqual(f.bounds.position, new PhysicalPosition(x, y));
  }
});

test("a window that only touches the edges of two offset monitors is centered", async () => {
  const f = fixture({
    windowState: { x: 1920, y: 160 },
    availableMonitors: async () => [primary, monitor(1920, -920)],
  });
  await f.restorePersistedManualWindow();
  assert.deepEqual(f.bounds.position, new PhysicalPosition(320, 180));
});

test("a disconnected monitor's position is discarded without dropping the saved size", async () => {
  const f = fixture({ windowState: { x: 2100, y: 80, width: 800, height: 450 } });
  await f.restorePersistedManualWindow();
  assert.deepEqual(f.bounds.size, new PhysicalSize(1600, 900));
  assert.deepEqual(f.bounds.position, new PhysicalPosition(160, 90));
});

test("a partially visible high-DPI window uses its physical extent after resizing", async () => {
  const f = fixture({ windowState: { x: -1300, y: 80, width: 800, height: 450 } });
  await f.restorePersistedManualWindow();
  assert.deepEqual(f.bounds.size, new PhysicalSize(1600, 900));
  assert.deepEqual(f.bounds.position, new PhysicalPosition(-1300, 80));
});

test("a delayed native resize does not invalidate an accessible saved position", async () => {
  const f = fixture({ windowState: { x: -1300, y: 80, width: 800, height: 450 } });
  let pending: LogicalSize | PhysicalSize | undefined;
  f.currentWindow.setSize = async (value) => { pending = value; };
  await f.restorePersistedManualWindow();
  assert.deepEqual(pending, new LogicalSize(800, 450));
  assert.deepEqual(f.bounds.position, new PhysicalPosition(-1300, 80));
});

test("GTK uses the requested smaller size when the resize is queued and the old frame is stale", async () => {
  const start = monitor(-1920, 0);
  start.workArea = { position: new PhysicalPosition(-1920, 40), size: new PhysicalSize(1920, 1040) };
  const f = fixture({
    start, userAgent: "X11; Linux x86_64",
    windowState: { x: -2820, y: 100, width: 600, height: 400, scaleFactor: 1 },
  });
  f.currentWindow.outerSize = async () => new PhysicalSize(0, 0);
  let pending: LogicalSize | PhysicalSize | undefined;
  f.currentWindow.setSize = async value => { pending = value; };
  await f.restorePersistedManualWindow();
  assert.deepEqual(pending, new LogicalSize(600, 400));
  assert.deepEqual(f.bounds.position, new PhysicalPosition(-1260, 360));
});

test("GTK scales negative monitor origins and saved coordinates independently of the startup display", async () => {
  const start = monitor(0, 0);
  const destination = monitor(-3840, 0, 2, 3840, 2160);
  const f = fixture({
    start, destination, userAgent: "X11; Linux x86_64",
    availableMonitors: async () => [start, destination],
    windowState: { x: -3200, y: 120, width: 900, height: 540, scaleFactor: 2 },
  });
  await f.restorePersistedManualWindow();
  assert.deepEqual(f.bounds.position, new PhysicalPosition(-3200, 120));
  assert.deepEqual(f.bounds.size, new PhysicalSize(1800, 1080));
});

test("Windows restores a partially visible 200% window from a 100% startup screen after a DPI change", async () => {
  const start = monitor(0, 0);
  const destination = monitor(-3840, 0, 2, 3840, 2160);
  const f = fixture({
    start, destination, availableMonitors: async () => [start, destination],
    windowState: { x: -4740, y: 100, width: 800, height: 450, scaleFactor: 2 },
  });
  await f.restorePersistedManualWindow();
  assert.deepEqual(f.bounds.position, new PhysicalPosition(-4740, 100));
  assert.deepEqual(f.bounds.size, new PhysicalSize(1600, 900));
});

test("Windows keeps a 100% window with 100 physical pixels of header visible on the 200% left screen", async () => {
  const start = monitor(0, 0, 2, 3840, 2160);
  const destination = monitor(3840, 600);
  const f = fixture({
    start, destination, availableMonitors: async () => [start, destination],
    windowState: { x: 3740, y: 550, width: 800, height: 600, scaleFactor: 1 },
  });
  await f.restorePersistedManualWindow();
  assert.deepEqual(f.bounds.position, new PhysicalPosition(3740, 550));
  assert.deepEqual(f.bounds.size, new PhysicalSize(800, 600));
});

for (const [scenario, savedScale] of [
  ["from a legacy state without a scale factor", {}],
  ["after the right screen changes from 100% to 125%", { scaleFactor: 1 }],
] as const) {
  test(`Windows restores a spanning window ${scenario}`, async () => {
    const left = monitor(0, 0, 2, 3840, 2160);
    const right = monitor(3840, 600, 1.25);
    const bounds = { x: 3740, y: 550, width: 800, height: 600 };
    // Only the left screen shows enough of the header, but the body is on the right.
    for (const start of [right, left]) {
      const f = fixture({
        start, destination: monitorByOverlap([left, right]), availableMonitors: async () => [left, right],
        windowState: { ...bounds, ...savedScale },
      });
      await f.restorePersistedManualWindow();
      assert.deepEqual(f.bounds.position, new PhysicalPosition(3740, 550));
      assert.deepEqual(f.bounds.size, new PhysicalSize(1000, 750));
      await f.persistCurrentManualWindow();
      assert.deepEqual(f.saves[0].windowState, { ...bounds, scaleFactor: 1.25, isMaximized: false });
    }
  });
}

test("Windows keeps a 200% window whose header reaches the 100% screen above it", async () => {
  const start = monitor(0, 0);
  const destination = monitor(-1280, 1080, 2, 3840, 2160);
  const f = fixture({
    start, destination, availableMonitors: async () => [start, destination],
    windowState: { x: -950, y: 970, width: 800, height: 600, scaleFactor: 2 },
  });
  await f.restorePersistedManualWindow();
  assert.deepEqual(f.bounds.position, new PhysicalPosition(-950, 970));
  assert.deepEqual(f.bounds.size, new PhysicalSize(1600, 1200));
});

test("Windows reaches the lower 200% screen even when the startup size only touches the upper screen", async () => {
  const upper = monitor(0, 0);
  const lower = monitor(-1280, 1080, 2, 3840, 2160);
  const screens = [upper, lower];
  const bounds = { x: -760, y: 440, width: 800, height: 600 };
  // At 800 × 600 only 40 px reach the upper screen. At 1600 × 1200 the
  // lower screen owns the window and 840 px of header reach the upper one.
  for (const saved of [{ scaleFactor: 2 }, {}, { scaleFactor: 1 }]) {
    const f = fixture({
      start: upper, destination: monitorByOverlap(screens), availableMonitors: async () => screens,
      windowState: { ...bounds, ...saved },
    });
    await f.restorePersistedManualWindow();
    assert.deepEqual(f.bounds.position, new PhysicalPosition(-760, 440));
    assert.equal(f.bounds.monitor, lower);
    assert.deepEqual(f.bounds.size, new PhysicalSize(1600, 1200));
    await f.persistCurrentManualWindow();
    assert.deepEqual(f.saves[0].windowState, { ...bounds, scaleFactor: 2, isMaximized: false });
  }
});

test("Windows honors the saved DPI when either side-by-side display could own the window", async () => {
  const left = monitor(0, 0);
  const right = monitor(1920, 0, 2, 3840, 2160);
  const screens = [left, right];
  for (const [start, target] of [[left, right], [right, left]]) {
    const scaleFactor = target.scaleFactor;
    const windowState = { x: 1300, y: 100, width: 800, height: 600, scaleFactor, isMaximized: false };
    const f = fixture({
      start, destination: monitorByOverlap(screens), availableMonitors: async () => screens, windowState,
    });
    await f.restorePersistedManualWindow();
    assert.equal(f.bounds.monitor, target);
    assert.deepEqual(f.bounds.position, new PhysicalPosition(1300, 100));
    assert.deepEqual(f.bounds.size, new PhysicalSize(800 * scaleFactor, 600 * scaleFactor));
    await f.persistCurrentManualWindow();
    assert.deepEqual(f.saves, [{ windowState }]);
  }
});

test("Windows restores the logical size if the native DPI stays at the startup scale", async () => {
  const start = monitor(0, 0);
  const right = monitor(1920, 0, 2, 3840, 2160);
  const f = fixture({
    start, destination: start, availableMonitors: async () => [start, right],
    windowState: { x: 1300, y: 100, width: 800, height: 600, scaleFactor: 2 },
  });
  await f.restorePersistedManualWindow();
  assert.deepEqual(f.actions[0], new PhysicalSize(1600, 1200));
  assert.deepEqual(f.bounds.position, new PhysicalPosition(1300, 100));
  assert.deepEqual(f.bounds.size, new PhysicalSize(800, 600));
});

test("Windows ignores a saved DPI that is no longer present when checking the header", async () => {
  const start = monitor(0, 0);
  const f = fixture({
    start, windowState: { x: -1100, y: 40, width: 800, height: 600, scaleFactor: 2 },
  });
  await f.restorePersistedManualWindow();
  assert.deepEqual(f.bounds.position, new PhysicalPosition(560, 240));
});

test("Windows recovers on the new monitor if the final native frame still misses its work area", async () => {
  const start = monitor(0, 0);
  const destination = monitor(1920, 0, 2, 2560, 1440);
  destination.workArea.size = new PhysicalSize(2560, 1360);
  const f = fixture({
    start, destination, availableMonitors: async () => [start, destination],
    windowState: { x: 2100, y: 100, width: 1600, height: 900, scaleFactor: 2 },
  });
  const move = f.currentWindow.setPosition;
  f.currentWindow.setPosition = async point => {
    await move(point);
    if (point.x === 2100) f.bounds.position = new PhysicalPosition(2100, 1380);
  };
  f.currentWindow.outerSize = async () => {
    const { size, monitor } = f.bounds;
    return monitor === start ? size : new PhysicalSize(size.width + 32, size.height + 18);
  };
  await f.restorePersistedManualWindow();
  assert.deepEqual(f.bounds.position, new PhysicalPosition(1920, 0));
  assert.deepEqual(await f.currentWindow.outerSize(), destination.workArea.size);
});

test("a 200% startup screen cannot make a legacy position visible on a 100% monitor", async () => {
  const f = fixture({
    availableMonitors: async () => [primary, monitor(-1920, 0)],
    windowState: { x: -3000, y: 100, width: 800, height: 450 },
  });
  await f.restorePersistedManualWindow();
  assert.deepEqual(f.bounds.position, new PhysicalPosition(160, 90));
  assert.ok(!f.actions.some(action => action instanceof PhysicalPosition && action.x === -3000));
});

test("the header must remain reachable beyond hidden borders and the taskbar", async () => {
  const start = monitor(0, 0);
  start.workArea.size = new PhysicalSize(1920, 1040);
  for (const [x, y] of [[1912, 100], [50, 1060], [100, -500]]) {
    const f = fixture({ start, frame: [16, 8], windowState: { x, y } });
    await f.restorePersistedManualWindow();
    assert.deepEqual(f.bounds.position, new PhysicalPosition(312, 156));
  }
});

test("a disconnected display's oversized window fits the remaining work area including its frame", async () => {
  const start = monitor(0, 0, 2);
  start.workArea = { position: new PhysicalPosition(40, 30), size: new PhysicalSize(1880, 980) };
  const f = fixture({
    start, frame: [32, 18],
    windowState: { x: 3000, y: 40, width: 2200, height: 1300, scaleFactor: 1 },
  });
  await f.restorePersistedManualWindow();
  const { x, y } = f.bounds.position;
  const { width, height } = await f.currentWindow.outerSize();
  assert.ok(x >= 40 && x + width <= 1920);
  assert.ok(y >= 30 && y + height <= 1010);
  assert.ok(Math.abs(x + width / 2 - 980) <= 1);
  assert.ok(Math.abs(y + height / 2 - 520) <= 1);
});

const macDesktop = () => {
  const laptop = monitor(0, 0, 2, 3024, 1964);
  // Tauri 2.10 reports the reduced height but leaves the menu bar offset out of y.
  laptop.workArea.size = new PhysicalSize(3024, 1898);
  const right = monitor(1512, 0, 1, 1024, 768);
  const upper = monitor(-266, -2160, 2, 3840, 2160);
  return {
    laptop, right, upper,
    userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)",
    availableMonitors: async () => [laptop, right, upper],
    macWorkAreas: [
      { x: 0, y: 33, width: 1512, height: 949, scaleFactor: 2 },
      { x: 1512, y: 0, width: 1024, height: 768, scaleFactor: 1 },
      { x: -133, y: -1080, width: 1920, height: 1080, scaleFactor: 2 },
    ],
  };
};

test("macOS preserves a reachable header near the bottom of the actual work area", async () => {
  const desktop = macDesktop();
  const f = fixture({
    ...desktop, start: desktop.laptop,
    windowState: { x: 600, y: 1840, width: 1066, height: 644, scaleFactor: 2 },
  });
  await f.restorePersistedManualWindow();
  assert.deepEqual(f.bounds.position, new PhysicalPosition(600, 1840));
  assert.ok(!f.actions.includes("center"));
});

test("macOS centers the legacy (-2318, -2100) window with only 40 points on the upper screen", async () => {
  const desktop = macDesktop();
  for (const start of [desktop.laptop, desktop.right]) {
    const f = fixture({
      ...desktop, start,
      windowState: { x: -2318, y: -2100, width: 1066, height: 644, isMaximized: false },
    });
    await f.restorePersistedManualWindow();
    assert.equal(f.actions.at(-1), "center");
    assert.deepEqual(f.bounds.size, start === desktop.laptop
      ? new PhysicalSize(2132, 1288)
      : new PhysicalSize(1024, 644));
    assert.ok(!f.actions.some(action => action instanceof LogicalPosition || action instanceof PhysicalPosition));
  }
});

test("macOS round-trips logical positions across a Retina laptop, 1× right screen and 2× upper screen", async () => {
  const desktop = macDesktop();
  const { laptop, right, upper, userAgent } = desktop;
  const rightRetina = monitor(3024, 0, 2, 2048, 1536);
  for (const [saved, start, destination, x, y] of [
    [right, laptop, right, 1680, 100],
    [upper, right, upper, 1000, -900],
    [rightRetina, laptop, right, 2050, 100],
  ] as const) {
    const original = fixture({ start: saved, userAgent });
    const point = new LogicalPosition(x, y);
    const size = new LogicalSize(600, 360);
    original.bounds.position = point.toPhysical(saved.scaleFactor);
    original.bounds.size = size.toPhysical(saved.scaleFactor);
    await original.persistCurrentManualWindow();
    const f = fixture({ ...desktop, start, destination, windowState: original.saves[0].windowState });
    await f.restorePersistedManualWindow();
    assert.deepEqual(f.bounds.position, point.toPhysical(destination.scaleFactor));
    assert.deepEqual(f.bounds.size, size.toPhysical(destination.scaleFactor));
  }
});

test("macOS recovers a legacy position without a scale factor on a connected Retina display", async () => {
  const start = monitor(0, 0);
  const destination = monitor(3840, 0, 2, 2880, 1800);
  const f = fixture({
    start, destination, userAgent: "Macintosh; Intel Mac OS X",
    availableMonitors: async () => [start, destination],
    windowState: { x: 4100, y: 200, width: 600, height: 400 },
  });
  await f.restorePersistedManualWindow();
  assert.deepEqual(f.bounds.position, new PhysicalPosition(4100, 200));
  assert.deepEqual(f.bounds.size, new PhysicalSize(1200, 800));
});

test("missing monitor data keeps the system placement instead of applying unverified coordinates", async () => {
  for (const availableMonitors of [async () => [], async () => { throw new Error("unavailable"); }]) {
    const f = fixture({ windowState: { x: -32000, y: -32000 }, availableMonitors });
    await f.restorePersistedManualWindow();
    assert.deepEqual(f.actions, []);
  }
});

test("a superseded playback stop cannot move or center the window after monitor lookup", async () => {
  for (const x of [100, 5000]) {
    let current = true;
    const f = fixture({
      windowState: { x, y: 80 },
      availableMonitors: async () => { current = false; return [primary]; },
    });
    await f.restorePersistedManualWindow(() => current);
    assert.deepEqual(f.actions, []);
  }
});

test("a superseded restore cannot resize or reposition again after switching DPI", async () => {
  const start = monitor(0, 0);
  const destination = monitor(-3840, 0, 2, 3840, 2160);
  const f = fixture({
    start, destination, availableMonitors: async () => [start, destination],
    windowState: { x: -1500, y: 100, width: 800, height: 450, scaleFactor: 2 },
  });
  let current = true;
  let actionsAtSwitch = 0;
  const move = f.currentWindow.setPosition;
  f.currentWindow.setPosition = async (value) => {
    await move(value);
    if (current) actionsAtSwitch = f.actions.length;
    current = false;
  };
  await f.restorePersistedManualWindow(() => current);
  assert.equal(current, false);
  assert.equal(f.actions.length, actionsAtSwitch);
});
