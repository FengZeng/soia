export type PlaybackEventIdentity = {
  generation: number;
  playbackKey: string;
  hls?: { isLive: boolean; seekable: boolean };
  receiverLive?: boolean;
};

export type PlaybackLoadPreparedPayload = PlaybackEventIdentity & {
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
