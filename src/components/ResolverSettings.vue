<script setup lang="ts">
import { ref } from "vue";
import CustomSelect from "./CustomSelect.vue";
import type { ResolverSettingsState } from "../composables/useResolverSettings";

const props = defineProps<{ resolver: ResolverSettingsState; label: string; invalid: boolean }>();
const { tr } = props.resolver;
const focused = ref(false);

function blurInput() {
  focused.value = false;
  void props.resolver.commitPath();
}
</script>

<template>
  <div class="resolver">
    <div class="resolver__field">
      <input
        :class="[
          resolver.choices.length > 1 ? 'panel__custom-select-trigger' : 'panel__input panel__input--path',
          {
            'panel__input--invalid': invalid && !resolver.editingServer,
            'resolver__input--detected': resolver.choices.length === 1 && resolver.displayValue === resolver.placeholder,
          },
        ]"
        type="text"
        enterkeyhint="done"
        autocapitalize="none"
        autocorrect="off"
        autocomplete="off"
        :spellcheck="false"
        :aria-label="label"
        :aria-invalid="invalid && !resolver.editingServer"
        :disabled="resolver.busy"
        :placeholder="resolver.placeholder"
        :value="focused ? resolver.value : resolver.displayValue"
        :title="resolver.suggestionHint || resolver.value || resolver.placeholder"
        :aria-description="resolver.suggestionHint"
        @focus="focused = true"
        @input="resolver.draft(($event.target as HTMLInputElement).value)"
        @blur="blurInput"
        @keydown.enter.prevent="!$event.isComposing && resolver.submit()"
        @keydown.esc.stop="resolver.draft()"
      />
      <CustomSelect
        v-if="resolver.choices.length > 1"
        arrow-only
        :disabled="resolver.busy"
        :aria-label="tr('Choose yt-dlp or a network service')"
        :model-value="resolver.selected"
        :options="resolver.choices"
        @update:model-value="resolver.choose"
      />
    </div>
    <label v-if="resolver.challenge" class="resolver__token">
      {{ tr("Access token") }}
      <input v-model="resolver.token" type="password" autocomplete="new-password" class="panel__input"
        enterkeyhint="done" :disabled="resolver.busy" :placeholder="tr('Enter token and press Enter')"
        @keydown.enter.prevent="!$event.isComposing && resolver.submit()" @keydown.esc.stop="resolver.draft()" />
      <span v-if="resolver.challenge.server.address.startsWith('http:')" class="panel__card-subtitle">
        {{ tr("HTTP is unencrypted. Use HTTPS for tokens.") }}
      </span>
    </label>
    <p v-if="resolver.error" class="panel__validation" role="status">{{ tr(resolver.error) }}</p>
  </div>
</template>

<style scoped>
.resolver {
  flex: 1;
  min-width: 0;
}

.resolver__field {
  position: relative;
  display: flex;
}

.resolver__field input {
  text-overflow: ellipsis;
}

.resolver__field input::placeholder,
.resolver__field .resolver__input--detected:not(:focus) {
  color: color-mix(in srgb, var(--text-color) 55%, transparent);
  opacity: 1;
}

.resolver__field > input.panel__custom-select-trigger {
  min-width: 0;
  box-sizing: border-box;
  padding-right: 36px;
  cursor: text;
}

.resolver__field:hover > input.panel__custom-select-trigger:not(.panel__input--invalid) {
  border-color: var(--panel-select-card-hover-border);
  background: var(--panel-select-card-hover-bg);
}

.resolver__field:focus-within > input.panel__custom-select-trigger:not(.panel__input--invalid) {
  border-color: var(--panel-select-card-focus-border);
  box-shadow: 0 0 0 2px var(--panel-select-card-focus-glow);
}

.resolver__token {
  display: grid;
  gap: 6px;
  margin-top: 8px;
  font-size: 12px;
}
</style>
