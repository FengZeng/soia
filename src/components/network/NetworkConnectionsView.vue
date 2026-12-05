<script setup lang="ts">
import { computed } from "vue";
import type { NetworkConnection } from "../../types/network";
import { settingsLocale, translateSettingsText } from "../../i18n";

const props = defineProps<{
  networkConnections: NetworkConnection[];
  onlineConnectionIds: ReadonlySet<string>;
  selectedConnection: string;
}>();

const emit = defineEmits<{
  (e: "open-browser", connectionId: string): void;
  (e: "edit", connection: NetworkConnection): void;
  (e: "delete", connection: NetworkConnection): void;
}>();

const tr = (text: string): string =>
  translateSettingsText(settingsLocale.value, text);

const formatProtocolLabel = (protocol: string) => {
  const normalized = protocol?.trim().toUpperCase();
  if (normalized === "SAMBA") return "SMB";
  if (normalized === "HTTP-DLNA") return "DLNA";
  return !normalized || normalized === "WEBDAV" ? "WebDAV" : normalized;
};

const formatConnectionAddress = ({ baseUrl, protocol }: NetworkConnection) => {
  const address = baseUrl?.trim();
  if (!address) return tr("Not configured");

  // Match the backend's HTTP URL normalization for older saved connections.
  const protocolName = protocol?.trim().toLowerCase() ?? "";
  const usesHttp = ["", "webdav", "dlna", "http-dlna"].includes(protocolName);
  const prefix = usesHttp && !/^[a-z][a-z\d+.-]*:\/\//i.test(address) ? "http://" : "";
  const input = prefix + address;
  let url: URL | undefined;
  try {
    url = new URL(input);
  } catch {
    // A malformed address can still expose user info in its authority.
  }
  if (url && !url.username && !url.password) return address;

  const authority = /^(?:https?|ftp):/i.test(url?.protocol ?? input)
    ? /^((?:https?|ftp):[/\\\t\r\n]*)[^/\\?#]*@/i
    : /^((?:[a-z][a-z\d+.-]*:)?\/\/)?[^/?#]*@/i;
  const masked = input.replace(authority, "$1");
  if (!url || masked !== input) return masked.slice(prefix.length) || tr("Not configured");

  // Use the parsed form if the original authority could not be isolated.
  url.username = "";
  url.password = "";
  return url.href.slice(prefix.length);
};

const cards = computed(() => props.networkConnections.map((connection) => ({
  connection,
  protocol: formatProtocolLabel(connection.protocol),
  address: formatConnectionAddress(connection),
  account: connection.username || tr("Anonymous"),
})));
</script>

<template>
  <div class="network-connections">
    <ul v-if="cards.length" class="network-connections__grid" role="list">
      <li
        v-for="{ connection, protocol, address, account } in cards"
        :key="connection.id"
        class="network-connection-card"
        :class="{ 'network-connection-card--active': connection.id === props.selectedConnection }"
      >
        <button
          class="network-connection-card__open"
          type="button"
          :aria-current="connection.id === props.selectedConnection ? 'true' : undefined"
          @click="emit('open-browser', connection.id)"
        >
          <span class="network-connection-card__header">
            <span class="network-connection-card__icon">
              <svg
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                stroke-width="1.6"
                stroke-linecap="round"
                aria-hidden="true"
              >
                <rect x="3" y="4" width="18" height="7" rx="2" />
                <rect x="3" y="13" width="18" height="7" rx="2" />
                <path d="M7 7.5h.01M7 16.5h.01M16 7.5h2M16 16.5h2" />
              </svg>
            </span>
            <span class="network-connection-card__status">
              <span class="network-connection-card__badge">{{ protocol }}</span>
              <span
                v-if="props.onlineConnectionIds.has(connection.id)"
                class="network-connection-card__online"
                role="img"
                :aria-label="tr('Online')"
                :title="tr('Online')"
              ></span>
            </span>
          </span>
          <span class="network-connection-card__details">
            <span class="network-connection-card__title" :title="connection.label">
              {{ connection.label }}
            </span>
            <span class="network-connection-card__address" :title="address">
              {{ address }}
            </span>
          </span>
          <svg
            class="network-connection-card__chevron"
            viewBox="0 0 16 16"
            fill="none"
            stroke="currentColor"
            stroke-width="1.5"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
          >
            <path d="m6 4 4 4-4 4" />
          </svg>
        </button>
        <div class="network-connection-card__footer">
          <span class="network-connection-card__account" :title="`${tr('User')}: ${account}`">
            {{ tr("User") }}: {{ account }}
          </span>
          <div class="network-connection-card__actions">
            <button
              class="network-connection-card__action"
              type="button"
              :aria-label="`${tr('Edit connection')} · ${connection.label}`"
              :title="tr('Edit connection')"
              @click="emit('edit', connection)"
            >
              <svg
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                stroke-width="2"
                stroke-linecap="round"
                stroke-linejoin="round"
                aria-hidden="true"
              >
                <path d="M12 20h9" />
                <path d="M16.5 3.5a2.12 2.12 0 0 1 3 3L7 19l-4 1 1-4 12.5-12.5Z" />
              </svg>
            </button>
            <button
              class="network-connection-card__action network-connection-card__action--remove"
              type="button"
              :aria-label="`${tr('Delete connection')} · ${connection.label}`"
              :title="tr('Delete connection')"
              @click="emit('delete', connection)"
            >
              <svg
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                stroke-width="1.8"
                stroke-linecap="round"
                stroke-linejoin="round"
                aria-hidden="true"
              >
                <path d="M4 7h16m-11 0V4h6v3m3 0-1 13H7L6 7m4 4v5m4-5v5" />
              </svg>
            </button>
          </div>
        </div>
      </li>
    </ul>
    <div v-else class="panel__empty network-connections__empty">
      <div class="panel__empty-title">{{ tr("No connections") }}</div>
      <div class="panel__empty-body">{{ tr("Scan for devices or add a connection manually.") }}</div>
    </div>
  </div>
</template>
