export type PlaybackEventIdentity = {
  generation: number;
  playbackKey: string;
  hls?: { isLive: boolean; seekable: boolean };
  receiverLive?: boolean;
};

export type SeekPreviewGrid = {
  width: number;
  height: number;
  columns: number;
  rows: number;
  frameCount: number;
};

type SeekPreviewLayout = SeekPreviewGrid & {
  medium?: SeekPreviewGrid;
  overview?: SeekPreviewGrid;
};

export type SeekPreviewSource = SeekPreviewLayout & { generation: number };

export type PlaybackLoadPreparedPayload = PlaybackEventIdentity & {
  seekPreview?: SeekPreviewLayout;
  resumePosition: number;
  castAccepted?: boolean;
  requestId?: string | null;
  continuationOf?: number;
};

export type PlaybackLoadStartedPayload = PlaybackEventIdentity & {
  requestId: string | null;
  revision: number;
  continuationOf?: number;
};

export type PlaybackLoadCancelledPayload = {
  generation: number;
  playbackKey: string | null;
  requestId?: string | null;
};
