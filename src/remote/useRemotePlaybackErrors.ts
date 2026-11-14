import { computed, ref, type Ref } from "vue";
import type { CoreClientError } from "../core-client/CoreClient";
import type { PlaybackSnapshotDto } from "../core-client/generated/PlaybackSnapshotDto";

type SourceErrorSnapshot = Pick<PlaybackSnapshotDto,
  "sourceLoadError" | "sourceLoading" | "playbackSessionId"
>;

export const useRemotePlaybackErrors = (
  snapshot: Readonly<Ref<SourceErrorSnapshot>>,
) => {
  const requestError = ref("");
  const sourceRequestError = ref("");
  const error = computed(
    () => requestError.value || snapshot.value.sourceLoadError || sourceRequestError.value,
  );

  const applySnapshot = (next: SourceErrorSnapshot) => {
    const previous = snapshot.value;
    if (
      next.sourceLoading ||
      (previous.sourceLoadError && !next.sourceLoadError) ||
      next.playbackSessionId !== previous.playbackSessionId
    ) {
      sourceRequestError.value = "";
    }
  };

  const reportSourceRequestError = (
    message: string,
    sessionId: string | null,
    type: CoreClientError["type"],
  ) => {
    if (type !== "core") {
      requestError.value = message;
      return;
    }
    if (snapshot.value.playbackSessionId === sessionId) sourceRequestError.value = message;
  };

  return { requestError, sourceRequestError, error, applySnapshot, reportSourceRequestError };
};
