import { computed, shallowRef, watch } from "vue";
import { settingsLocale, translateSettingsText } from "../i18n";

const toast = shallowRef<{ message: string }>();

export const showAppToast = (message: string) => {
  toast.value = { message };
};

export const useAppToast = () => {
  watch(toast, (notice, _, onCleanup) => {
    if (!notice) return;
    const timer = window.setTimeout(() => { toast.value = undefined; }, 5000);
    onCleanup(() => window.clearTimeout(timer));
  }, { immediate: true });

  return computed(() => translateSettingsText(settingsLocale.value, toast.value?.message));
};
