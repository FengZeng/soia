import { computed, ref } from "vue";
import { invoke } from "@tauri-apps/api/core";
import {
    loadUiState,
    saveUiState,
} from "./useUiStateStore";

export type AudioEffectPreset =
    | "off"
    | "movies"
    | "music"
    | "gaming"
    | "custom";

export type AudioEffectsState = {
    enabled: boolean;
    preset: AudioEffectPreset;
    surroundDepth: number;
    ambience: number;
    clarity: number;
    bassBoost: number;
    dynamicBoost: number;
};

export type AudioEffectParameter =
    | "surroundDepth"
    | "ambience"
    | "clarity"
    | "bassBoost"
    | "dynamicBoost";

type PresetValues = Pick<AudioEffectsState, AudioEffectParameter>;

type StoredAudioEffectsState = Partial<AudioEffectsState> & {
    globalEnabled?: boolean;
};

export const AUDIO_EFFECT_PRESETS: Record<
    Exclude<AudioEffectPreset, "off" | "custom">,
    PresetValues
> = {
    movies: {
        surroundDepth: 28,
        ambience: 16,
        clarity: 45,
        bassBoost: 35,
        dynamicBoost: 45,
    },
    music: {
        surroundDepth: 18,
        ambience: 10,
        clarity: 58,
        bassBoost: 32,
        dynamicBoost: 20,
    },
    gaming: {
        surroundDepth: 34,
        ambience: 20,
        clarity: 52,
        bassBoost: 40,
        dynamicBoost: 55,
    },
};

const DEFAULT_AUDIO_EFFECTS_STATE: AudioEffectsState = {
    enabled: false,
    preset: "off",
    surroundDepth: 28,
    ambience: 16,
    clarity: 45,
    bassBoost: 35,
    dynamicBoost: 30,
};

const LOCAL_AUDIO_EFFECTS_MAX_ENTRIES = 100;
const AUDIO_EFFECTS_FILTER_LABEL = "@soia_audio_effects";
const PARAMETER_KEYS: AudioEffectParameter[] = [
    "surroundDepth",
    "ambience",
    "clarity",
    "bassBoost",
    "dynamicBoost",
];
const PRESETS = new Set<AudioEffectPreset>([
    "off",
    "movies",
    "music",
    "gaming",
    "custom",
]);

const clamp = (value: number, min: number, max: number) =>
    Math.min(max, Math.max(min, value));

const normalizeAudioEffectsState = (
    value?: StoredAudioEffectsState,
): AudioEffectsState => {
    const normalized = { ...DEFAULT_AUDIO_EFFECTS_STATE };
    normalized.enabled = value?.enabled === true;
    normalized.preset = PRESETS.has(value?.preset as AudioEffectPreset)
        ? (value?.preset as AudioEffectPreset)
        : normalized.enabled
          ? "custom"
          : "off";
    for (const key of PARAMETER_KEYS) {
        const candidate = value?.[key];
        if (typeof candidate === "number" && Number.isFinite(candidate)) {
            normalized[key] = clamp(Math.round(candidate), 0, 100);
        }
    }
    if (!normalized.enabled || normalized.preset === "off") {
        normalized.enabled = false;
        normalized.preset = "off";
    }
    return normalized;
};

const buildFilter = (state: AudioEffectsState) => {
    if (!state.enabled) return "";
    const filters: string[] = [];

    if (state.dynamicBoost > 0) {
        const maxGain = (1 + (state.dynamicBoost / 100) * 9).toFixed(1);
        filters.push(`dynaudnorm=f=150:g=15:p=0.95:m=${maxGain}`);
    }
    if (state.surroundDepth > 0) {
        const width = (1 + (state.surroundDepth / 100) * 0.65).toFixed(2);
        filters.push(`extrastereo=m=${width}`);
    }
    if (state.ambience > 0) {
        const delay = Math.round(25 + (state.ambience / 100) * 45);
        const decay = (0.05 + (state.ambience / 100) * 0.25).toFixed(2);
        filters.push(`aecho=0.85:0.35:${delay}:${decay}`);
    }
    if (state.bassBoost > 0) {
        const gain = ((state.bassBoost / 100) * 12).toFixed(1);
        filters.push(`bass=g=${gain}`);
    }
    if (state.clarity > 0) {
        const gain = ((state.clarity / 100) * 8).toFixed(1);
        filters.push(`treble=g=${gain}`);
    }

    return filters.length ? `lavfi=[${filters.join(",")}]` : "";
};

const globalAudioEffectsEnabled = ref(false);
const globalAudioEffectsState = ref<AudioEffectsState>({
    ...DEFAULT_AUDIO_EFFECTS_STATE,
});
const localAudioEffectsState = ref<AudioEffectsState>({
    ...DEFAULT_AUDIO_EFFECTS_STATE,
});
const localAudioEffectsByMediaKey = new Map<string, AudioEffectsState>();
const currentLocalMediaKey = ref("");
const effectsSuspended = ref(false);

const activeAudioEffectsState = computed(() =>
    globalAudioEffectsEnabled.value
        ? globalAudioEffectsState.value
        : localAudioEffectsState.value,
);

let initializePromise: Promise<void> | null = null;
let localMediaRevision = 0;
let applyTimer: ReturnType<typeof setTimeout> | null = null;
let persistTimer: ReturnType<typeof setTimeout> | null = null;
let persistQueue = Promise.resolve();
let applyQueue = Promise.resolve();
// Only skip redundant removals. A rebuilt audio route still needs every reapply.
let effectsFilterApplied = false;

const buildPersistedState = () => ({
    audioEffects: {
        globalEnabled: globalAudioEffectsEnabled.value,
        ...globalAudioEffectsState.value,
    },
});

const persistNow = () => {
    if (persistTimer !== null) {
        window.clearTimeout(persistTimer);
        persistTimer = null;
    }
    const state = buildPersistedState();
    persistQueue = persistQueue
        .then(() => saveUiState(state))
        .catch((error) => {
            console.warn("Failed to save audio effects:", error);
        });
    return persistQueue;
};

const persistDebounced = () => {
    if (!globalAudioEffectsEnabled.value) return;
    if (persistTimer !== null) window.clearTimeout(persistTimer);
    persistTimer = window.setTimeout(() => {
        persistTimer = null;
        void persistNow();
    }, 350);
};

const removeEffectsFilter = async () => {
    if (!effectsFilterApplied) return;
    try {
        await invoke("mpv_run_command", {
            args: ["af", "remove", AUDIO_EFFECTS_FILTER_LABEL],
        });
        effectsFilterApplied = false;
    } catch {
        // Keep retrying on the next apply if the route changed during removal.
    }
};

const applyCurrentEffectsToMpv = async () => {
    if (effectsSuspended.value) {
        await removeEffectsFilter();
        return;
    }
    const filter = buildFilter(activeAudioEffectsState.value);
    if (!filter) {
        await removeEffectsFilter();
        return;
    }
    try {
        await invoke("mpv_run_command", {
            args: [
                "af",
                "add",
                `${AUDIO_EFFECTS_FILTER_LABEL}:${filter}`,
            ],
        });
        effectsFilterApplied = true;
    } catch {
        // Media may not be loaded yet, or the active audio route may be passthrough.
    }
};

const applyEffectsToMpv = () => {
    if (applyTimer !== null) {
        window.clearTimeout(applyTimer);
        applyTimer = null;
    }
    // Serialize commands and read the latest state when each command runs.
    applyQueue = applyQueue.then(applyCurrentEffectsToMpv);
    return applyQueue;
};

const scheduleApply = () => {
    if (applyTimer !== null) window.clearTimeout(applyTimer);
    applyTimer = window.setTimeout(() => {
        applyTimer = null;
        void applyEffectsToMpv();
    }, 80);
};

const initialize = () => {
    if (initializePromise) return initializePromise;
    initializePromise = (async () => {
        const stored = await loadUiState<{
            audioEffects?: StoredAudioEffectsState;
        }>();
        const persisted = stored?.audioEffects;
        globalAudioEffectsEnabled.value = persisted?.globalEnabled === true;
        globalAudioEffectsState.value = normalizeAudioEffectsState(persisted);
        if (globalAudioEffectsEnabled.value && !effectsSuspended.value) {
            await applyEffectsToMpv();
        }
    })();
    return initializePromise;
};

const rememberLocalState = () => {
    const mediaKey = currentLocalMediaKey.value;
    if (!mediaKey) return;
    localAudioEffectsByMediaKey.delete(mediaKey);
    localAudioEffectsByMediaKey.set(mediaKey, {
        ...localAudioEffectsState.value,
    });
    if (localAudioEffectsByMediaKey.size > LOCAL_AUDIO_EFFECTS_MAX_ENTRIES) {
        const oldestKey = localAudioEffectsByMediaKey.keys().next().value;
        if (oldestKey) localAudioEffectsByMediaKey.delete(oldestKey);
    }
};

export const useAudioEffects = () => {
    void initialize();

    const setGlobalAudioEffectsEnabled = async (enabled: boolean) => {
        const mediaRevision = localMediaRevision;
        await initialize();
        if (effectsSuspended.value) return;
        if (!globalAudioEffectsEnabled.value && mediaRevision !== localMediaRevision) return;
        if (globalAudioEffectsEnabled.value === enabled) return;
        if (enabled) {
            globalAudioEffectsState.value = { ...localAudioEffectsState.value };
        } else {
            localAudioEffectsState.value = { ...globalAudioEffectsState.value };
            rememberLocalState();
        }
        globalAudioEffectsEnabled.value = enabled;
        const persisted = persistNow();
        await applyEffectsToMpv();
        await persisted;
    };

    const setPreset = async (preset: AudioEffectPreset) => {
        const mediaRevision = localMediaRevision;
        await initialize();
        if (effectsSuspended.value) return;
        if (!globalAudioEffectsEnabled.value && mediaRevision !== localMediaRevision) return;
        const target = globalAudioEffectsEnabled.value
            ? globalAudioEffectsState
            : localAudioEffectsState;
        if (preset === "off") {
            target.value = { ...target.value, enabled: false, preset: "off" };
        } else if (preset === "custom") {
            target.value = { ...target.value, enabled: true, preset: "custom" };
        } else {
            target.value = {
                ...target.value,
                ...AUDIO_EFFECT_PRESETS[preset],
                enabled: true,
                preset,
            };
        }
        if (globalAudioEffectsEnabled.value) {
            void persistNow();
        } else {
            rememberLocalState();
        }
        scheduleApply();
    };

    const setParameter = async (
        key: AudioEffectParameter,
        value: number,
    ) => {
        const mediaRevision = localMediaRevision;
        await initialize();
        if (effectsSuspended.value || !Number.isFinite(value)) return;
        if (!globalAudioEffectsEnabled.value && mediaRevision !== localMediaRevision) return;
        const target = globalAudioEffectsEnabled.value
            ? globalAudioEffectsState
            : localAudioEffectsState;
        target.value = {
            ...target.value,
            [key]: clamp(Math.round(value), 0, 100),
            enabled: true,
            preset: "custom",
        };
        if (globalAudioEffectsEnabled.value) {
            persistDebounced();
        } else {
            rememberLocalState();
        }
        scheduleApply();
    };

    const bindAudioEffectsForMedia = (mediaKey: string) => {
        localMediaRevision += 1;
        const normalizedKey = mediaKey.trim();
        currentLocalMediaKey.value = normalizedKey;
        const storedPerMedia = normalizedKey
            ? localAudioEffectsByMediaKey.get(normalizedKey)
            : undefined;
        if (normalizedKey && storedPerMedia) {
            localAudioEffectsByMediaKey.delete(normalizedKey);
            localAudioEffectsByMediaKey.set(normalizedKey, {
                ...storedPerMedia,
            });
        }
        localAudioEffectsState.value = storedPerMedia
            ? { ...storedPerMedia }
            : { ...DEFAULT_AUDIO_EFFECTS_STATE };
    };

    const reapplyEffects = async () => {
        await initialize();
        await applyEffectsToMpv();
    };

    const setSuspended = async (suspended: boolean) => {
        effectsSuspended.value = suspended;
        await initialize();
        await applyEffectsToMpv();
    };

    return {
        audioEffectsState: activeAudioEffectsState,
        globalAudioEffectsEnabled,
        setGlobalAudioEffectsEnabled,
        setPreset,
        setParameter,
        bindAudioEffectsForMedia,
        reapplyEffects,
        setSuspended,
    };
};
