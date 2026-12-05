import { computed, onUnmounted, shallowRef, watch, type Ref } from "vue";
import { invoke } from "@tauri-apps/api/core";
import type { NetworkConnection } from "../types/network";

const REFRESH_INTERVAL_MS = 30_000;

type Target = Pick<NetworkConnection, "id" | "protocol" | "baseUrl">;

export const useNetworkReachability = (
  connections: Readonly<Ref<NetworkConnection[]>>,
  discoveryRevision: Readonly<Ref<number>>,
  isVisible: () => boolean,
) => {
  const targets = computed<Target[]>((previous = []) => {
    const previousById = new Map(previous.map((target) => [target.id, target]));
    const current = connections.value.map(({ id, protocol, baseUrl }) => {
      // An address edit starts a new target so earlier results cannot mark it online.
      const target = previousById.get(id);
      return target?.protocol === protocol && target.baseUrl === baseUrl
        ? target
        : { id, protocol, baseUrl };
    });
    return current.length === previous.length && current.every((target, index) => target === previous[index])
      ? previous
      : current;
  });
  // Keep the last completed check available while the list is hidden or refreshing.
  const reachableTargets = shallowRef<ReadonlySet<Target>>(new Set());
  const onlineConnectionIds = computed(() => new Set(
    targets.value
      .filter((target) => reachableTargets.value.has(target))
      .map((target) => target.id),
  ));

  let active = false;
  let checking = false;
  let checkQueued = false;
  let visibilityGeneration = 0;
  let timer: ReturnType<typeof setTimeout> | undefined;

  const refreshReachability = async () => {
    clearTimeout(timer);
    if (!active || !targets.value.length) return;
    if (checking) {
      checkQueued = true;
      return;
    }

    checking = true;
    const generation = visibilityGeneration;
    const checkedTargets = targets.value;
    const result = await invoke<string[]>("check_network_connections", {
      targets: checkedTargets,
    }).catch(() => null);
    if (result !== null && active && generation === visibilityGeneration) {
      const onlineIds = new Set(result);
      reachableTargets.value = new Set(
        checkedTargets.filter((target) => onlineIds.has(target.id)),
      );
    }
    checking = false;

    if (checkQueued) {
      checkQueued = false;
      void refreshReachability();
    } else if (active && targets.value.length) {
      timer = setTimeout(refreshReachability, REFRESH_INTERVAL_MS);
    }
  };

  const stopChecking = () => {
    active = false;
    checkQueued = false;
    visibilityGeneration += 1;
    clearTimeout(timer);
  };

  watch([isVisible, targets, discoveryRevision], ([visible]) => {
    if (!visible) {
      stopChecking();
      return;
    }
    active = true;
    void refreshReachability();
  }, { immediate: true });

  onUnmounted(stopChecking);

  return { onlineConnectionIds };
};
