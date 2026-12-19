import { reactive } from "vue";
import { tauriPlaylistClient, type PlaylistDeletionPreview } from "../core-client/tauriPlaylistClient";
import { FAVORITES_PLAYLIST_ID, type Playlist } from "../types/playlist";

type DeletionTarget = {
  id: string;
  revision: number;
  name: string;
  entryCount: number;
  pending: boolean;
};

export const usePlaylistDeletion = ({
  findPlaylistById, deletePlaylist, hasPendingDownloads, forgetPlaylist,
}: {
  findPlaylistById: (id: string) => Playlist | null;
  deletePlaylist: (id: string, revision: number, downloadToken: string | null) => Promise<number>;
  hasPendingDownloads: (id: string) => boolean;
  forgetPlaylist: (id: string) => void;
}) => {
  const state = reactive({
    target: null as DeletionTarget | null,
    preview: null as PlaylistDeletionPreview | null,
    loading: false,
    previewFailed: false,
    saving: false,
    deleteFailed: false,
    failedCount: 0,
  });

  const close = () => {
    if (state.saving) return;
    state.target = null;
    state.preview = null;
    state.loading = false;
    state.previewFailed = false;
    state.deleteFailed = false;
    state.failedCount = 0;
  };

  const reload = async () => {
    const target = state.target;
    if (!target || state.loading || state.saving || state.failedCount) return;
    state.loading = true;
    state.preview = null;
    state.previewFailed = false;
    try {
      const preview = await tauriPlaylistClient.previewDeletion(target.id);
      if (state.target === target && !state.saving) state.preview = preview;
    } catch {
      if (state.target === target && !state.saving) state.previewFailed = true;
    } finally {
      if (state.target === target) state.loading = false;
    }
  };

  const request = (id: string) => {
    if (state.target || id === FAVORITES_PLAYLIST_ID) return;
    const playlist = findPlaylistById(id);
    if (!playlist?.coreRevision) return;
    state.target = {
      id, revision: playlist.coreRevision, name: playlist.name,
      entryCount: playlist.entryCount ?? playlist.entries.length,
      pending: hasPendingDownloads(id),
    };
    return reload();
  };

  const confirm = async (removeDownloads: boolean) => {
    const target = state.target;
    if (!target || state.saving || state.failedCount) return;
    const token = removeDownloads && state.preview?.removable ? state.preview.token : null;
    if (removeDownloads && !token) return;
    state.saving = true;
    state.deleteFailed = false;
    try {
      state.failedCount = await deletePlaylist(target.id, target.revision, token);
    } catch {
      // Re-read the playlist and the file list. Never carry the checkbox into a new preview.
      state.saving = false;
      close();
      const retry = request(target.id);
      if (state.target) state.deleteFailed = true;
      return retry;
    }
    state.saving = false;
    forgetPlaylist(target.id);
    if (!state.failedCount) close();
  };

  return { state, request, close, reload, confirm };
};
