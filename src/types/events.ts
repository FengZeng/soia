export type PlaybackEventIdentity = {
  generation: number;
  playbackKey: string;
};

export type PlaybackLoadPreparedPayload = PlaybackEventIdentity & {
  resumePosition: number;
  requestId?: string | null;
};

export type PlaybackLoadStartedPayload = PlaybackEventIdentity & {
  requestId: string | null;
  revision: number;
};

export type PlaybackLoadCancelledPayload = {
  generation: number;
  playbackKey: string | null;
  requestId?: string | null;
};
