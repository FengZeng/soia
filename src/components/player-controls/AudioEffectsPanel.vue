<script setup lang="ts">
import { computed } from "vue";
import type {
    AudioEffectParameter,
    AudioEffectPreset,
    AudioEffectsState,
} from "../../composables/useAudioEffects";
import ControlSlider from "./ControlSlider.vue";

const props = defineProps<{
    state: AudioEffectsState;
    globalEnabled: boolean;
    unavailable: boolean;
}>();

const emit = defineEmits<{
    (event: "set-global-enabled", enabled: boolean): void;
    (event: "set-preset", preset: AudioEffectPreset): void;
    (event: "set-parameter", key: AudioEffectParameter, value: number): void;
}>();

const presets: Array<{ value: AudioEffectPreset; label: string }> = [
    { value: "off", label: "Off" },
    { value: "movies", label: "Movies" },
    { value: "music", label: "Music" },
    { value: "gaming", label: "Gaming" },
    { value: "custom", label: "Custom" },
];

const controls: Array<{ key: AudioEffectParameter; label: string }> = [
    { key: "surroundDepth", label: "Surround" },
    { key: "ambience", label: "Ambience" },
    { key: "clarity", label: "Clarity" },
    { key: "bassBoost", label: "Bass Boost" },
    { key: "dynamicBoost", label: "Dynamic Boost" },
];

const slidersDisabled = computed(() => props.unavailable || props.state.preset === "off");
const globalTooltip = computed(() => props.globalEnabled
    ? "Applies to all media and is saved. Turn off to keep these effects for this media."
    : "Apply these effects to all media and remember them.");

const toggleGlobal = () => {
    if (props.unavailable) return;
    emit("set-global-enabled", !props.globalEnabled);
};

const selectPreset = (preset: AudioEffectPreset) => {
    if (props.unavailable) return;
    emit("set-preset", preset);
};

const setParameter = (key: AudioEffectParameter, value: number) => {
    if (slidersDisabled.value || !Number.isFinite(value)) return;
    emit("set-parameter", key, value);
};
</script>

<template>
    <div class="audio-effects-panel">
        <div class="track-menu__header audio-effects__header">
            <span>Audio</span>
            <button
                class="audio-effects__global"
                type="button"
                :disabled="unavailable"
                :aria-pressed="globalEnabled"
                aria-label="Apply audio effects to all media"
                :title="globalTooltip"
                @click.stop="toggleGlobal"
            >
                <span class="audio-effects__global-label">Global</span>
                <span
                    class="audio-effects__global-switch"
                    :class="{ 'audio-effects__global-switch--on': globalEnabled }"
                    aria-hidden="true"
                >
                    <span class="audio-effects__global-thumb"></span>
                </span>
            </button>
        </div>
        <div class="track-menu__list track-menu__list--settings">
            <p v-if="unavailable" class="audio-effects__notice">
                Audio effects require decoded PCM output and are unavailable during passthrough.
            </p>
            <div class="audio-effects__presets" role="group" aria-label="Audio effect presets">
                <button
                    v-for="preset in presets"
                    :key="preset.value"
                    type="button"
                    class="panel__crop-preset audio-effects__preset"
                    :disabled="unavailable"
                    :aria-pressed="state.preset === preset.value"
                    :class="{ 'audio-effects__preset--active': state.preset === preset.value }"
                    @click="selectPreset(preset.value)"
                >
                    {{ preset.label }}
                </button>
            </div>
            <fieldset
                class="audio-effects__sliders"
                :class="{ 'audio-effects__sliders--disabled': slidersDisabled }"
                :disabled="slidersDisabled"
                :inert="slidersDisabled || undefined"
                :aria-disabled="slidersDisabled"
                aria-label="Audio effect levels"
            >
                <ControlSlider
                    v-for="control in controls"
                    :key="control.key"
                    :label="control.label"
                    :value="state[control.key]"
                    :min="0"
                    :max="100"
                    :step="1"
                    unit="%"
                    :precision="0"
                    @change="setParameter(control.key, $event)"
                    @reset="setParameter(control.key, 0)"
                />
            </fieldset>
        </div>
    </div>
</template>

<style scoped>
.audio-effects-panel {
    display: flex;
    min-width: 0;
    min-height: 0;
    flex: 1;
    flex-direction: column;
}

.audio-effects__header {
    margin-bottom: 0;
}

.audio-effects__global {
    border: none;
    background: transparent;
    color: rgba(255, 255, 255, 0.92);
    display: inline-flex;
    align-items: center;
    gap: 6px;
    border-radius: 8px;
    padding: 4px 6px;
    cursor: pointer;
    transition: background-color 0.2s ease;
}

.audio-effects__global:hover {
    background: rgba(255, 255, 255, 0.1);
}

.audio-effects__global-label {
    font-size: 12px;
    font-weight: 600;
}

.audio-effects__global-switch {
    width: 26px;
    height: 12px;
    background: rgba(255, 255, 255, 0.28);
    border-radius: 999px;
    display: inline-flex;
    align-items: center;
    padding: 2px;
    transition: background-color 0.2s ease;
}

.audio-effects__global-switch--on {
    background: #8fb3ff;
}

.audio-effects__global-thumb {
    width: 10px;
    height: 10px;
    border-radius: 50%;
    background: #fff;
    transform: translateX(0);
    transition: transform 0.2s ease;
}

.audio-effects__global-switch--on .audio-effects__global-thumb {
    transform: translateX(12px);
}

.audio-effects__presets {
    display: grid;
    grid-template-columns: repeat(6, minmax(0, 1fr));
    gap: 6px;
}

.audio-effects__preset {
    grid-column: span 2;
    min-width: 0;
    min-height: 28px;
    padding: 5px 8px;
    border-radius: 8px;
    text-align: center;
    white-space: nowrap;
}

.audio-effects__preset:nth-child(n + 4) {
    grid-column: span 3;
}

.audio-effects__preset:focus-visible {
    outline: 2px solid #8fb3ff;
    outline-offset: 2px;
}

.audio-effects__sliders {
    display: flex;
    min-width: 0;
    margin: 0;
    padding: 0;
    border: none;
    flex-direction: column;
    gap: 14px;
    transition: opacity 0.18s ease;
}

.audio-effects__sliders--disabled {
    pointer-events: none;
    opacity: 0.42;
}

.audio-effects__notice {
    margin: 0;
    padding: 8px 10px;
    border: 1px solid rgba(143, 179, 255, 0.28);
    border-radius: 7px;
    background: rgba(143, 179, 255, 0.09);
    color: rgba(223, 234, 255, 0.82);
    font-size: 11px;
    line-height: 1.4;
}

.audio-effects__preset--active {
    background: rgba(143, 179, 255, 0.22) !important;
    border-color: rgba(143, 179, 255, 0.75) !important;
    color: #dfeaff !important;
}

.audio-effects__global:disabled,
.panel__crop-preset:disabled {
    cursor: not-allowed;
    opacity: 0.45;
}
</style>
