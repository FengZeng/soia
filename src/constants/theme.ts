export type AppTheme = "system" | "light" | "dark" | "graphite";

type StoredSettingItemLike = { label?: string; value?: string };
type StoredSettingGroupLike = { title?: string; items?: StoredSettingItemLike[] };

export const THEME_SETTING_GROUP_TITLE = "Appearance";
export const THEME_SETTING_LABEL = "Theme";
export const THEME_SYSTEM_OPTION = "System (Auto)";
export const THEME_LIGHT_OPTION = "Light";
export const THEME_DARK_OPTION = "Dark";
export const THEME_GRAPHITE_OPTION = "Graphite";
export const THEME_OPTIONS = [
    THEME_SYSTEM_OPTION,
    THEME_LIGHT_OPTION,
    THEME_DARK_OPTION,
    THEME_GRAPHITE_OPTION,
];

const optionToTheme: Record<string, AppTheme> = {
    [THEME_SYSTEM_OPTION]: "system",
    [THEME_LIGHT_OPTION]: "light",
    [THEME_DARK_OPTION]: "dark",
    [THEME_GRAPHITE_OPTION]: "graphite",
};

const getThemeFromSettingValue = (value?: string): AppTheme =>
    optionToTheme[value ?? ""] ?? "graphite";

const extractThemeSettingValue = (
    groups?: StoredSettingGroupLike[],
): string | undefined => {
    if (!groups?.length) return undefined;
    const appearanceGroup = groups.find(
        (group) => group.title === THEME_SETTING_GROUP_TITLE,
    );
    const themeItem = appearanceGroup?.items?.find(
        (item) => item.label === THEME_SETTING_LABEL,
    );
    return themeItem?.value;
};

export const extractAppThemeFromSettingGroups = (
    groups?: StoredSettingGroupLike[],
): AppTheme => getThemeFromSettingValue(extractThemeSettingValue(groups));

let androidNightMode: MediaQueryList | undefined;

// Some toolbar icons have explicit light-theme styles. Keep them in sync
// with Android's system bars when the user selects System (Auto).
const applyAndroidNightMode = ({ matches }: MediaQueryList | MediaQueryListEvent) => {
    document.documentElement.dataset.theme = matches ? "dark" : "light";
};

export const applyAppTheme = (theme: AppTheme) => {
    if (typeof document === "undefined") return;
    const root = document.documentElement;
    if (root.dataset.platform === "android") {
        androidNightMode?.removeEventListener("change", applyAndroidNightMode);
        if (theme === "system") {
            androidNightMode ??= window.matchMedia("(prefers-color-scheme: dark)");
            androidNightMode.addEventListener("change", applyAndroidNightMode);
            root.style.colorScheme = "";
            applyAndroidNightMode(androidNightMode);
            return;
        }
    }
    if (theme === "system") {
        root.removeAttribute("data-theme");
        root.style.colorScheme = "";
        return;
    }
    root.setAttribute("data-theme", theme);
    root.style.colorScheme = theme === "light" ? "light" : "dark";
};

export const applyThemeFromSettingGroups = (
    groups?: StoredSettingGroupLike[],
) => {
    const theme = extractAppThemeFromSettingGroups(groups);
    applyAppTheme(theme);
};
