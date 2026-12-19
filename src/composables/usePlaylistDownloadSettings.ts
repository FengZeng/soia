import { invoke } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-dialog";
import { onScopeDispose, ref, watch, type Ref } from "vue";
import { getSettingsLocale, translateSettingsText } from "../i18n";
import type { Playlist } from "../types/playlist";

export type PlaylistDownloadSettings = {
  directory: string | null;
  maxHeight: number | null;
  videoCodec: string | null;
};

type DownloadDefaults = { directory: string; maxHeight: number; videoCodec: string };

export const usePlaylistDownloadSettings = (
  playlist: Readonly<Ref<Pick<Playlist, "id" | "name"> | null>>,
  close: () => void,
) => {
  const draft = ref<PlaylistDownloadSettings | null>(null);
  const defaults = ref<DownloadDefaults | null>(null);
  const loading = ref(false);
  const saving = ref(false);
  const choosing = ref(false);
  const error = ref("");
  let generation = 0;

  const reload = async () => {
    const request = ++generation;
    const target = playlist.value;
    draft.value = null;
    defaults.value = null;
    error.value = "";
    saving.value = false;
    choosing.value = false;
    loading.value = !!target;
    if (!target) return;

    try {
      const response = await invoke<{ settings: PlaylistDownloadSettings; defaults: DownloadDefaults }>(
        "get_playlist_download_settings", { playlistId: target.id, playlistName: target.name },
      );
      if (request !== generation) return;
      draft.value = response.settings;
      defaults.value = response.defaults;
    } catch {
      if (request === generation) error.value = "Could not load download settings. Try again.";
    } finally {
      if (request === generation) loading.value = false;
    }
  };

  const chooseDirectory = async () => {
    const settings = draft.value;
    if (!settings || saving.value || choosing.value) return;
    const request = generation;
    choosing.value = true;
    error.value = "";
    try {
      const selected = await open({
        title: translateSettingsText(getSettingsLocale(), "Select playlist download folder"),
        defaultPath: settings.directory ?? defaults.value?.directory,
        directory: true,
        multiple: false,
      });
      if (request === generation && selected) settings.directory = selected;
    } catch {
      if (request === generation) error.value = "Could not open the folder picker. Try again.";
    } finally {
      if (request === generation) choosing.value = false;
    }
  };

  const save = async () => {
    if (!playlist.value || !draft.value || saving.value || choosing.value) return;
    const request = generation;
    saving.value = true;
    error.value = "";
    try {
      await invoke("save_playlist_download_settings", {
        playlistId: playlist.value.id,
        settings: { ...draft.value },
      });
      if (request === generation) close();
    } catch {
      if (request === generation) error.value = "Could not save download settings. Try again.";
    } finally {
      if (request === generation) saving.value = false;
    }
  };

  watch(() => playlist.value?.id, reload, { immediate: true, flush: "sync" });
  onScopeDispose(() => { generation += 1; });

  return { draft, defaults, loading, saving, choosing, error, reload, chooseDirectory, save };
};
