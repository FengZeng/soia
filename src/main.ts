import { invoke, isTauri } from "@tauri-apps/api/core";
import { createApp } from "vue";
import App from "./App.vue";
import "./styles/android.css";
// import "./styles.css";

const userAgent = window.navigator.userAgent;

if (/\bandroid\b/i.test(userAgent)) {
    document.documentElement.setAttribute("data-platform", "android");
} else if (/\bwindows\b/i.test(userAgent)) {
    document.documentElement.setAttribute("data-platform", "windows");
} else if (/\blinux\b/i.test(userAgent)) {
    document.documentElement.setAttribute("data-platform", "linux");
} else if (/mac|darwin/i.test(userAgent)) {
    document.documentElement.setAttribute("data-platform", "macos");
}

if (!import.meta.env.DEV) {
    window.addEventListener("contextmenu", (event) => {
        event.preventDefault();
    });
}

const mount = () => createApp(App).mount("#app");
if (document.documentElement.dataset.platform === "android" && isTauri()) {
    void invoke("wait_for_android_player").then(mount, mount);
} else {
    mount();
}
