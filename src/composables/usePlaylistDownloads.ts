import { computed, onMounted, onUnmounted, reactive, ref, shallowRef, watch, type Ref } from "vue";
import { Channel, invoke, isTauri, Resource } from "@tauri-apps/api/core";
import { FAVORITES_PLAYLIST_ID, type Playlist, type PlaylistEntry } from "../types/playlist";
import { bilibiliDownloadId } from "../utils/bilibili";
import type { YoutubeDownloadProgress } from "../utils/youtubeDownloadProgress";

type DownloadTarget = { key: string; url: string };
type DownloadAction = "download" | "queued" | "downloading" | "reveal";
type DownloadProgress = { completed: number; total: number };
type DownloadBatch = { progress: DownloadProgress; keys: ReadonlySet<string> };
type BatchDownloadFailure = { total: number; errorsByKey: Map<string, string> };
export type PlaylistDownloadMenu = {
  state: "settings" | "checking" | "download" | "downloading" | "downloaded" | "retry";
  progress?: DownloadProgress;
  currentVideo?: YoutubeDownloadProgress;
  error?: string;
};

const youtubeHosts = new Set([
  "youtube.com", "www.youtube.com", "m.youtube.com", "music.youtube.com",
]);
const youtubeEmbedHosts = new Set(["youtube-nocookie.com", "www.youtube-nocookie.com"]);

const youtubeVideoId = (source: string): string | null => {
  let url: URL;
  try {
    url = new URL(source.trim());
  } catch {
    return null;
  }
  if ((url.protocol !== "https:" && url.protocol !== "http:") ||
    url.username || url.password || url.port) return null;
  const { hostname } = url;
  const path = url.pathname.replace(/\/+$/, "");
  let id: string | null | undefined;
  if (hostname === "youtu.be" || hostname === "www.youtu.be") {
    id = /^\/([^/]+)$/.exec(path)?.[1];
  } else if (youtubeHosts.has(hostname)) {
    id = path === "/watch"
      ? url.searchParams.get("v")
      : /^\/(?:shorts|live|embed|v)\/([^/]+)$/.exec(path)?.[1];
  } else if (youtubeEmbedHosts.has(hostname)) {
    id = /^\/embed\/([^/]+)$/.exec(path)?.[1];
  }
  return id && /^[A-Za-z0-9_-]{11}$/.test(id) ? id : null;
};

const downloadVideoId = (source: string) => bilibiliDownloadId(source) ?? youtubeVideoId(source);

const toDownloadTarget = (playlistId: string, entry: PlaylistEntry): DownloadTarget | null => {
  const id = downloadVideoId(entry.path);
  // URL aliases share a file within a playlist, but each playlist has its own folder.
  return id ? { key: `${playlistId}:${id}`, url: entry.path } : null;
};

const playlistIdFromKey = (key: string) => key.slice(0, key.lastIndexOf(":"));

const toDownloadTargets = (playlistId: string, entries: PlaylistEntry[]) =>
  entries.map((entry) => toDownloadTarget(playlistId, entry))
    .filter((target): target is DownloadTarget => target !== null);

const uniqueTargets = (targets: DownloadTarget[]) =>
  [...new Map(targets.map((target) => [target.key, target])).values()];

const getPlaylistTargets = (playlist: Playlist | null): DownloadTarget[] => {
  if (!playlist || playlist.id === FAVORITES_PLAYLIST_ID || !playlist.entries.length) return [];
  if (playlist.entryCount !== undefined && playlist.entries.length !== playlist.entryCount) return [];
  const targets = toDownloadTargets(playlist.id, playlist.entries);
  return targets.length === playlist.entries.length ? uniqueTargets(targets) : [];
};

const errorMessage = (error: unknown, fallback: string) => {
  if (typeof error === "string" && error.trim()) return error.trim();
  if (error instanceof Error && error.message.trim()) return error.message.trim();
  return fallback;
};

// Capture immediately and handle rejection even while another download occupies the queue.
const captureDownloadSettings = (playlist: Playlist) => invoke<number>("capture_youtube_download_settings", {
  playlistId: playlist.id, playlistName: playlist.name,
}).then(
  (id) => ({ resource: new Resource(id) }),
  (error: unknown) => ({ error }),
);
type DownloadSettingsRequest = ReturnType<typeof captureDownloadSettings>;

export const usePlaylistDownloads = ({
  activePlaylist, entries, isOpen, findPlaylistById, ensurePlaylistEntries,
}: {
  activePlaylist: Readonly<Ref<Playlist | null>>;
  entries: Readonly<Ref<PlaylistEntry[]>>;
  isOpen: Readonly<Ref<boolean>>;
  findPlaylistById: (playlistId: string) => Playlist | null;
  ensurePlaylistEntries: (playlistId: string) => Promise<Playlist | null>;
}) => {
  const supported = isTauri() && !/Android|iPhone|iPad|iPod/i.test(navigator.userAgent);
  const downloaded = reactive(new Set<string>());
  const pending = reactive(new Map<string, Promise<void>>());
  const runningDownload = ref<string>();
  const runningProgress = shallowRef<YoutubeDownloadProgress>();
  const batches = reactive(new Map<string, DownloadBatch>());
  const checkingPlaylists = reactive(new Set<string>());
  const failedPlaylistChecks = reactive(new Set<string>());
  const errors = reactive(new Map<string, string>());
  const batchFailures = reactive(new Map<string, BatchDownloadFailure>());
  // A deleted playlist's UUID cannot be reused. Ignore late IPC replies even after its queue is gone.
  const forgottenPlaylists = new Set<string>();
  let queue = Promise.resolve();
  let refreshGeneration = 0;

  const activeId = computed(() => activePlaylist.value?.id);
  const targets = computed(() => supported && activeId.value
    ? toDownloadTargets(activeId.value, entries.value)
    : []);

  const markDownloaded = (playlistId: string, key: string) => {
    downloaded.add(key);
    const failure = batchFailures.get(playlistId);
    if (failure?.errorsByKey.delete(key) && !failure.errorsByKey.size) {
      batchFailures.delete(playlistId);
    }
  };

  const getDownloadError = (playlistId: string) => {
    const error = errors.get(playlistId);
    const failure = batchFailures.get(playlistId);
    if (error || !failure) return error;
    const summary = `${failure.errorsByKey.size} of ${failure.total} videos could not be downloaded.`;
    const detail = failure.errorsByKey.values().next().value;
    return detail ? `${summary} ${detail}` : summary;
  };

  const downloadActions = computed<ReadonlyMap<string, DownloadAction>>(() => new Map(
    targets.value.map(({ key, url }) => {
      if (downloaded.has(key)) return [url, "reveal"];
      if (runningDownload.value === key) return [url, "downloading"];
      return [url, pending.has(key) ? "queued" : "download"];
    }),
  ));
  const downloadProgress = computed<ReadonlyMap<string, YoutubeDownloadProgress>>(() => {
    const key = runningDownload.value;
    const progress = runningProgress.value;
    return new Map(progress ? targets.value.filter((target) => target.key === key)
      .map(({ url }) => [url, progress]) : []);
  });
  const downloadError = computed(() => activeId.value ? getDownloadError(activeId.value) : undefined);

  const getPlaylistDownloadMenu = (playlist: Playlist): PlaylistDownloadMenu | undefined => {
    if (!supported) return undefined;
    const { id } = playlist;
    const error = getDownloadError(id);
    const batch = batches.get(id);
    if (batch) {
      const key = runningDownload.value;
      const currentVideo = key && batch.keys.has(key) ? runningProgress.value : undefined;
      return { state: "downloading", progress: batch.progress, currentVideo, error };
    }
    if (checkingPlaylists.has(id)) return { state: "checking" };
    if (failedPlaylistChecks.has(id)) return { state: "retry", error };
    const playlistTargets = getPlaylistTargets(playlist);
    if (!playlistTargets.length) {
      // Favorites and playlists containing unsupported entries still allow individual downloads.
      return playlist.entries.some((entry) => downloadVideoId(entry.path)) ? { state: "settings" } : undefined;
    }
    const state = playlistTargets.every(({ key }) => downloaded.has(key)) ? "downloaded" : "download";
    return { state, error };
  };

  const checkDownloadedFiles = async (playlistId: string, targets: DownloadTarget[], isCurrent = () => true) => {
    if (!targets.length) return;
    const checked = targets.map(({ key, url }) => ({ key, url, wasDownloaded: downloaded.has(key) }));
    try {
      const files = await invoke<Record<string, string>>("get_youtube_downloads", {
        playlistId,
        urls: checked.map(({ url }) => url),
      });
      if (!isCurrent() || forgottenPlaylists.has(playlistId)) return;
      for (const { key, url, wasDownloaded } of checked) {
        // Keep a download that finished while the filesystem check was in flight.
        if (pending.has(key) || wasDownloaded !== downloaded.has(key)) continue;
        if (files[url]) markDownloaded(playlistId, key);
        else downloaded.delete(key);
      }
    } catch (error) {
      console.warn("Failed to check playlist downloads", error);
    }
  };

  const refreshDownloads = async () => {
    const generation = ++refreshGeneration;
    if (!isOpen.value || !activeId.value || forgottenPlaylists.has(activeId.value)) return;
    await checkDownloadedFiles(activeId.value, uniqueTargets(targets.value), () => generation === refreshGeneration);
  };

  const preparePlaylistDownload = async (playlistId: string) => {
    const playlist = supported ? findPlaylistById(playlistId) : null;
    if (!playlist || playlist.id === FAVORITES_PLAYLIST_ID || playlist.entryCount === 0 ||
      forgottenPlaylists.has(playlistId) || checkingPlaylists.has(playlistId) || batches.has(playlistId)) return;
    if (failedPlaylistChecks.delete(playlistId)) errors.delete(playlistId);
    checkingPlaylists.add(playlistId);
    try {
      const loaded = await ensurePlaylistEntries(playlistId);
      if (forgottenPlaylists.has(playlistId)) return;
      if (!loaded && findPlaylistById(playlistId)) throw new Error("Could not load this playlist.");
      await checkDownloadedFiles(playlistId, getPlaylistTargets(loaded));
    } catch (error) {
      if (forgottenPlaylists.has(playlistId)) return;
      failedPlaylistChecks.add(playlistId);
      errors.set(playlistId, errorMessage(error, "Could not load this playlist."));
    } finally {
      checkingPlaylists.delete(playlistId);
    }
  };

  watch([targets, isOpen], refreshDownloads, { immediate: true });
  if (supported) {
    onMounted(() => window.addEventListener("focus", refreshDownloads));
    onUnmounted(() => {
      refreshGeneration += 1;
      window.removeEventListener("focus", refreshDownloads);
    });
  }

  const enqueue = (playlistId: string, { key, url }: DownloadTarget, settings: DownloadSettingsRequest) => {
    const task = queue.then(async () => {
      let acceptingProgress = true;
      try {
        if (forgottenPlaylists.has(playlistId) || downloaded.has(key)) return;
        const job = await settings;
        if (forgottenPlaylists.has(playlistId)) return;
        if ("error" in job) throw job.error;
        const onProgress = new Channel<YoutubeDownloadProgress>();
        onProgress.onmessage = (progress) => {
          if (acceptingProgress && runningDownload.value === key) runningProgress.value = progress;
        };
        runningDownload.value = key;
        runningProgress.value = { stage: "preparing" };
        await invoke<string>("download_youtube_video", {
          downloadSettingsId: job.resource.rid, url, onProgress,
        });
        if (!forgottenPlaylists.has(playlistId)) markDownloaded(playlistId, key);
      } finally {
        acceptingProgress = false;
        runningProgress.value = undefined;
        runningDownload.value = undefined;
        pending.delete(key);
      }
    });
    pending.set(key, task);
    queue = task.catch(() => {});
    return task;
  };

  const enqueueDownloads = async (playlist: Playlist, targets: DownloadTarget[], progress?: DownloadProgress) => {
    let settings: DownloadSettingsRequest | undefined;
    const tasks = targets.map((target) => {
      let task = pending.get(target.key);
      if (!task) {
        settings ??= captureDownloadSettings(playlist);
        task = enqueue(playlist.id, target, settings);
      }
      return progress ? task.finally(() => { progress.completed += 1; }) : task;
    });
    const results = await Promise.allSettled(tasks);
    const job = await settings;
    if (job && "resource" in job) {
      await job.resource.close().catch((error) => console.warn("Failed to release download settings", error));
    }
    return results;
  };

  const dismissDownloadError = (playlistId = activeId.value) => {
    if (!playlistId) return;
    errors.delete(playlistId);
    batchFailures.delete(playlistId);
  };

  const hasPendingDownloads = (playlistId: string): boolean => {
    for (const key of pending.keys()) {
      if (playlistIdFromKey(key) === playlistId) return true;
    }
    return false;
  };

  const forgetPlaylist = (playlistId: string) => {
    forgottenPlaylists.add(playlistId);
    for (const key of pending.keys()) {
      if (playlistIdFromKey(key) === playlistId) pending.delete(key);
    }
    for (const key of downloaded) {
      if (playlistIdFromKey(key) === playlistId) downloaded.delete(key);
    }
    if (runningDownload.value && playlistIdFromKey(runningDownload.value) === playlistId) {
      runningDownload.value = undefined;
      runningProgress.value = undefined;
    }
    batches.delete(playlistId);
    checkingPlaylists.delete(playlistId);
    failedPlaylistChecks.delete(playlistId);
    dismissDownloadError(playlistId);
  };

  const downloadEntry = async (entry: PlaylistEntry) => {
    const playlist = activePlaylist.value;
    if (!supported || !playlist || forgottenPlaylists.has(playlist.id)) return;
    const playlistId = playlist.id;
    const target = toDownloadTarget(playlistId, entry);
    if (!target || downloaded.has(target.key)) return;
    errors.delete(playlistId);
    const [result] = await enqueueDownloads(playlist, [target]);
    if (result.status === "rejected" && !forgottenPlaylists.has(playlistId)) {
      errors.set(playlistId, errorMessage(result.reason, "Could not download this video."));
    }
  };

  const downloadPlaylist = async (playlistId: string) => {
    if (!supported || forgottenPlaylists.has(playlistId) ||
      batches.has(playlistId) || checkingPlaylists.has(playlistId)) return;
    const playlist = findPlaylistById(playlistId);
    if (!playlist) return;
    const remaining = getPlaylistTargets(playlist).filter(({ key }) => !downloaded.has(key));
    if (!remaining.length) return;
    dismissDownloadError(playlistId);
    const progress = reactive({ completed: 0, total: remaining.length });
    batches.set(playlistId, { progress, keys: new Set(remaining.map(({ key }) => key)) });
    try {
      const results = await enqueueDownloads(playlist, remaining, progress);
      if (forgottenPlaylists.has(playlistId)) return;
      const errorsByKey = new Map<string, string>();
      results.forEach((result, index) => {
        const { key } = remaining[index];
        if (result.status === "rejected" && !downloaded.has(key)) {
          errorsByKey.set(key, errorMessage(result.reason, ""));
        }
      });
      if (errorsByKey.size) batchFailures.set(playlistId, { total: remaining.length, errorsByKey });
    } finally {
      batches.delete(playlistId);
    }
  };

  const revealDownload = async (entry: PlaylistEntry) => {
    const playlistId = activeId.value;
    if (!playlistId || !supported || forgottenPlaylists.has(playlistId)) return;
    errors.delete(playlistId);
    try {
      await invoke("reveal_youtube_download", { playlistId, url: entry.path });
    } catch (error) {
      if (forgottenPlaylists.has(playlistId)) return;
      errors.set(playlistId, errorMessage(error, "Could not open the download folder."));
      await refreshDownloads();
    }
  };

  return {
    downloadActions,
    downloadProgress,
    downloadError,
    hasPendingDownloads,
    forgetPlaylist,
    getPlaylistDownloadMenu,
    preparePlaylistDownload,
    dismissDownloadError,
    downloadEntry,
    downloadPlaylist,
    revealDownload,
  };
};
