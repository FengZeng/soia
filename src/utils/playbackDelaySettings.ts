import {
  DEFAULT_DELAY_SLIDER_MAX,
  DELAY_SLIDER_MAX_SETTING_LABEL,
} from "../mock/settings";

type SettingGroupValues = {
  items: Array<{ label: string; value: string; usesDefault?: boolean }>;
};

export const getDelaySliderMax = (groups?: SettingGroupValues[]): number => {
  const items = groups?.flatMap((group) => group.items) ?? [];
  const current = items.find((item) => item.label === DELAY_SLIDER_MAX_SETTING_LABEL);
  const legacy = items.find((item) => item.label === "DELAY_SLIDER_MAX");
  const setting = current ?? legacy;
  if (setting?.usesDefault === true) return DEFAULT_DELAY_SLIDER_MAX;
  const value = Number(setting?.value);
  if (!Number.isSafeInteger(value) || value < 1) return DEFAULT_DELAY_SLIDER_MAX;

  // Unmarked settings used 120s under the legacy key, then 90s under the current key.
  if (setting?.usesDefault === undefined && value === (current ? 90 : 120)) {
    return DEFAULT_DELAY_SLIDER_MAX;
  }
  return value;
};
