import { computed, onMounted, onUnmounted, reactive, ref, shallowRef, watch, type Ref } from "vue";
import { Channel, invoke, isTauri } from "@tauri-apps/api/core";
import { FAVORITES_PLAYLIST_ID, type Playlist, type PlaylistEntry } from "../types/playlist";
import type { YoutubeDownloadProgress } from "../utils/youtubeDownloadProgress";

type DownloadTarget = { id: string; url: string };
type DownloadAction = "download" | "queued" | "downloading" | "reveal";
type DownloadProgress = { completed: number; total: number };
type DownloadBatch = { progress: DownloadProgress; videoIds: ReadonlySet<string> };
type BatchDownloadFailure = { total: number; errorsByVideoId: Map<string, string> };
export type PlaylistDownloadMenu = {
  state: "checking" | "download" | "downloading" | "downloaded" | "retry";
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

const toDownloadTarget = (entry: PlaylistEntry): DownloadTarget | null => {
  const id = youtubeVideoId(entry.path);
  return id ? { id, url: entry.path } : null;
};

const toDownloadTargets = (entries: PlaylistEntry[]) =>
  entries.map(toDownloadTarget).filter((target): target is DownloadTarget => target !== null);

const uniqueTargets = (targets: DownloadTarget[]) =>
  [...new Map(targets.map((target) => [target.id, target])).values()];

const getPlaylistTargets = (playlist: Playlist | null): DownloadTarget[] => {
  if (!playlist || playlist.id === FAVORITES_PLAYLIST_ID || !playlist.entries.length) return [];
  if (playlist.entryCount !== undefined && playlist.entries.length !== playlist.entryCount) return [];
  const targets = toDownloadTargets(playlist.entries);
  return targets.length === playlist.entries.length ? uniqueTargets(targets) : [];
};

const errorMessage = (error: unknown, fallback: string) => {
  if (typeof error === "string" && error.trim()) return error.trim();
  if (error instanceof Error && error.message.trim()) return error.message.trim();
  return fallback;
};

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
  let queue = Promise.resolve();
  let refreshGeneration = 0;

  const activeId = computed(() => activePlaylist.value?.id);
  const targets = computed(() => supported ? toDownloadTargets(entries.value) : []);

  const markDownloaded = (videoId: string) => {
    if (downloaded.has(videoId)) return;
    downloaded.add(videoId);
    for (const [playlistId, failure] of batchFailures) {
      if (failure.errorsByVideoId.delete(videoId) && !failure.errorsByVideoId.size) {
        batchFailures.delete(playlistId);
      }
    }
  };

  const getDownloadError = (playlistId: string) => {
    const error = errors.get(playlistId);
    const failure = batchFailures.get(playlistId);
    if (error || !failure) return error;
    const summary = `${failure.errorsByVideoId.size} of ${failure.total} videos could not be downloaded.`;
    const detail = failure.errorsByVideoId.values().next().value;
    return detail ? `${summary} ${detail}` : summary;
  };

  const downloadActions = computed<ReadonlyMap<string, DownloadAction>>(() => new Map(
    targets.value.map(({ id, url }) => {
      if (downloaded.has(id)) return [url, "reveal"];
      if (runningDownload.value === id) return [url, "downloading"];
      return [url, pending.has(id) ? "queued" : "download"];
    }),
  ));
  const downloadProgress = computed<ReadonlyMap<string, YoutubeDownloadProgress>>(() => {
    const id = runningDownload.value;
    const progress = runningProgress.value;
    return new Map(progress ? targets.value.filter((target) => target.id === id)
      .map(({ url }) => [url, progress]) : []);
  });
  const downloadError = computed(() => activeId.value ? getDownloadError(activeId.value) : undefined);

  const getPlaylistDownloadMenu = (playlist: Playlist): PlaylistDownloadMenu | undefined => {
    if (!supported) return undefined;
    const { id } = playlist;
    const error = getDownloadError(id);
    const batch = batches.get(id);
    if (batch) {
      const videoId = runningDownload.value;
      const currentVideo = videoId && batch.videoIds.has(videoId) ? runningProgress.value : undefined;
      return { state: "downloading", progress: batch.progress, currentVideo, error };
    }
    if (checkingPlaylists.has(id)) return { state: "checking" };
    if (failedPlaylistChecks.has(id)) return { state: "retry", error };
    const playlistTargets = getPlaylistTargets(playlist);
    if (!playlistTargets.length) return undefined;
    const state = playlistTargets.every(({ id }) => downloaded.has(id)) ? "downloaded" : "download";
    return { state, error };
  };

  const checkDownloadedFiles = async (targets: DownloadTarget[], isCurrent = () => true) => {
    if (!targets.length) return;
    const checked = targets.map(({ id, url }) => ({ id, url, wasDownloaded: downloaded.has(id) }));
    try {
      const files = await invoke<Record<string, string>>("get_youtube_downloads", {
        urls: checked.map(({ url }) => url),
      });
      if (!isCurrent()) return;
      for (const { id, url, wasDownloaded } of checked) {
        // Keep a download that finished while the filesystem check was in flight.
        if (pending.has(id) || wasDownloaded !== downloaded.has(id)) continue;
        if (files[url]) markDownloaded(id);
        else downloaded.delete(id);
      }
    } catch (error) {
      console.warn("Failed to check YouTube downloads", error);
    }
  };

  const refreshDownloads = async () => {
    const generation = ++refreshGeneration;
    if (!isOpen.value) return;
    await checkDownloadedFiles(uniqueTargets(targets.value), () => generation === refreshGeneration);
  };

  const preparePlaylistDownload = async (playlistId: string) => {
    const playlist = supported ? findPlaylistById(playlistId) : null;
    if (!playlist || playlist.id === FAVORITES_PLAYLIST_ID || playlist.entryCount === 0 ||
      checkingPlaylists.has(playlistId) || batches.has(playlistId)) return;
    if (failedPlaylistChecks.delete(playlistId)) errors.delete(playlistId);
    checkingPlaylists.add(playlistId);
    try {
      const loaded = await ensurePlaylistEntries(playlistId);
      if (!loaded && findPlaylistById(playlistId)) throw new Error("Could not load this playlist.");
      await checkDownloadedFiles(getPlaylistTargets(loaded));
    } catch (error) {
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

  const enqueue = ({ id, url }: DownloadTarget): Promise<void> => {
    const existing = pending.get(id);
    if (existing) return existing;
    const task = queue.then(async () => {
      let acceptingProgress = true;
      try {
        if (downloaded.has(id)) return;
        const onProgress = new Channel<YoutubeDownloadProgress>();
        onProgress.onmessage = (progress) => {
          if (acceptingProgress) runningProgress.value = progress;
        };
        runningDownload.value = id;
        runningProgress.value = { stage: "preparing" };
        await invoke<string>("download_youtube_video", { url, onProgress });
        markDownloaded(id);
      } finally {
        acceptingProgress = false;
        runningProgress.value = undefined;
        runningDownload.value = undefined;
        pending.delete(id);
      }
    });
    pending.set(id, task);
    queue = task.catch(() => {});
    return task;
  };

  const dismissDownloadError = (playlistId = activeId.value) => {
    if (!playlistId) return;
    errors.delete(playlistId);
    batchFailures.delete(playlistId);
  };

  const downloadEntry = async (entry: PlaylistEntry) => {
    const playlistId = activeId.value;
    const target = supported ? toDownloadTarget(entry) : null;
    if (!playlistId || !target) return;
    errors.delete(playlistId);
    try {
      await enqueue(target);
    } catch (error) {
      errors.set(playlistId, errorMessage(error, "Could not download this video."));
    }
  };

  const downloadPlaylist = async (playlistId: string) => {
    if (!supported || batches.has(playlistId) || checkingPlaylists.has(playlistId)) return;
    const playlist = findPlaylistById(playlistId);
    const remaining = getPlaylistTargets(playlist).filter(({ id }) => !downloaded.has(id));
    if (!remaining.length) return;
    dismissDownloadError(playlistId);
    const progress = reactive({ completed: 0, total: remaining.length });
    batches.set(playlistId, { progress, videoIds: new Set(remaining.map(({ id }) => id)) });
    try {
      const results = await Promise.allSettled(remaining.map((target) => enqueue(target).finally(() => {
        progress.completed += 1;
      })));
      const errorsByVideoId = new Map<string, string>();
      results.forEach((result, index) => {
        const { id } = remaining[index];
        if (result.status === "rejected" && !downloaded.has(id)) {
          errorsByVideoId.set(id, errorMessage(result.reason, ""));
        }
      });
      if (errorsByVideoId.size) batchFailures.set(playlistId, { total: remaining.length, errorsByVideoId });
    } finally {
      batches.delete(playlistId);
    }
  };

  const revealDownload = async (entry: PlaylistEntry) => {
    const playlistId = activeId.value;
    if (!playlistId || !supported) return;
    errors.delete(playlistId);
    try {
      await invoke("reveal_youtube_download", { url: entry.path });
    } catch (error) {
      errors.set(playlistId, errorMessage(error, "Could not open the download folder."));
      await refreshDownloads();
    }
  };

  return {
    downloadActions,
    downloadProgress,
    downloadError,
    getPlaylistDownloadMenu,
    preparePlaylistDownload,
    dismissDownloadError,
    downloadEntry,
    downloadPlaylist,
    revealDownload,
  };
};
