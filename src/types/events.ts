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

export type SeekPreviewLayout = SeekPreviewGrid & {
  timestamps?: number[];
  medium?: SeekPreviewGrid;
  overview?: SeekPreviewGrid;
};

export type SeekPreviewSource = SeekPreviewLayout & { generation: number };

export type PlaybackLoadPreparedPayload = PlaybackEventIdentity & {
  seekPreview?: SeekPreviewLayout;
  seekPreviewPending?: boolean;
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
