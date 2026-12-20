import { formatByteSize } from "./formatByteSize";
import { formatTime } from "./formatTime";

export type YoutubeDownloadProgress = {
  stage: "preparing" | "downloading" | "merging";
  track?: "video" | "audio" | null;
  downloadedBytes?: number | null;
  totalBytes?: number | null;
  speedBytesPerSecond?: number | null;
  etaSeconds?: number | null;
};

const isNonNegativeNumber = (value: number | null | undefined): value is number =>
  typeof value === "number" && Number.isFinite(value) && value >= 0;

const formatTransferBytes = (bytes: number) => formatByteSize(bytes).replace(" ", "\u00a0");

export const formatPlaylistDownloadProgress = (
  progress: YoutubeDownloadProgress,
  tr: (text: string) => string,
): string => {
  if (progress.stage === "preparing") return tr("Preparing download…");
  if (progress.stage === "merging") return tr("Merging audio and video…");

  const { track, downloadedBytes, totalBytes, speedBytesPerSecond, etaSeconds } = progress;
  const label = tr(track === "video" ? "Video" : track === "audio" ? "Audio" : "Downloading");
  const details: string[] = [];
  if (isNonNegativeNumber(downloadedBytes)) {
    const amount = isNonNegativeNumber(totalBytes) && totalBytes > 0
      ? `${Math.min(100, Math.floor(downloadedBytes / totalBytes * 100))}%`
      : formatTransferBytes(downloadedBytes);
    details.push(`${label}\u00a0${amount}`);
  }
  if (isNonNegativeNumber(speedBytesPerSecond) && speedBytesPerSecond > 0) {
    details.push(`${formatTransferBytes(speedBytesPerSecond)}/s`);
  }
  if (isNonNegativeNumber(etaSeconds) && etaSeconds > 0) {
    details.push(tr(`${formatTime(Math.ceil(etaSeconds))}\u00a0left`));
  }
  if (!details.length) return tr(track ? `Downloading ${track}…` : "Downloading…");
  if (!isNonNegativeNumber(downloadedBytes)) details.unshift(label);
  return details.join(" · ");
};
