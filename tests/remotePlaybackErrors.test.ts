import assert from "node:assert/strict";
import test from "node:test";
import { ref } from "vue";
import { useRemotePlaybackErrors } from "../src/remote/useRemotePlaybackErrors.ts";

type ErrorSnapshot = {
  sourceLoadError: string | null;
  sourceLoading: boolean;
  playbackSessionId: string | null;
};

const createErrors = () => {
  const snapshot = ref<ErrorSnapshot>({
    sourceLoadError: null,
    sourceLoading: false,
    playbackSessionId: "session-1",
  });
  const errors = useRemotePlaybackErrors(snapshot);
  const apply = (change: Partial<ErrorSnapshot>) => {
    const next = { ...snapshot.value, ...change };
    errors.applySnapshot(next);
    snapshot.value = next;
  };
  return { ...errors, apply };
};

test("clears the remote source error when an internal playlist recovers", () => {
  const errors = createErrors();

  errors.apply({ sourceLoadError: "First playlist item failed" });
  assert.equal(errors.error.value, "First playlist item failed");
  errors.apply({ sourceLoadError: null });
  assert.equal(errors.error.value, "");
});

test("retains command errors across source failure, recovery and loading snapshots", () => {
  const errors = createErrors();
  errors.requestError.value = "Volume command failed";

  errors.apply({ sourceLoadError: "First playlist item failed" });
  assert.equal(errors.error.value, "Volume command failed");
  errors.apply({ sourceLoadError: null });
  assert.equal(errors.error.value, "Volume command failed");
  errors.apply({ sourceLoading: true });
  assert.equal(errors.requestError.value, "Volume command failed");
});

test("retains a transport error until explicitly cleared without losing source errors", () => {
  const errors = createErrors();
  errors.reportSourceRequestError("Connection lost", "session-1", "transport");

  errors.apply({ sourceLoading: true });
  errors.apply({ sourceLoading: false, playbackSessionId: "session-2" });
  assert.equal(errors.error.value, "Connection lost");
  errors.apply({ sourceLoadError: "Current source failed" });
  errors.requestError.value = "";
  assert.equal(errors.error.value, "Current source failed");
  errors.apply({ sourceLoadError: null });
  assert.equal(errors.error.value, "");
});

test("clears a failed loading RPC when another client starts a new source", () => {
  const errors = createErrors();
  errors.apply({ sourceLoadError: "Preparation failed" });
  errors.reportSourceRequestError("Preparation failed", "session-1", "core");
  assert.equal(errors.error.value, "Preparation failed");

  errors.apply({ sourceLoading: true, sourceLoadError: null });
  errors.apply({ sourceLoading: false, playbackSessionId: "session-2" });
  assert.equal(errors.error.value, "");
  errors.reportSourceRequestError("Late old preparation failure", "session-1", "core");
  assert.equal(errors.error.value, "", "a late failure must not replace the newer source");
});

test("retains loading RPC failures on old progress but clears them on recovery", () => {
  const errors = createErrors();
  errors.reportSourceRequestError("Navigation failed", "session-1", "core");
  errors.apply({});
  assert.equal(errors.error.value, "Navigation failed");

  errors.apply({ sourceLoadError: "Navigation failed" });
  errors.apply({ sourceLoadError: null });
  assert.equal(errors.error.value, "");
});

test("clears loading RPC errors when a new successful session skips a loading snapshot", () => {
  const errors = createErrors();
  errors.reportSourceRequestError("Preparation failed", "session-1", "core");
  errors.apply({ playbackSessionId: "session-2" });
  assert.equal(errors.error.value, "");
});
