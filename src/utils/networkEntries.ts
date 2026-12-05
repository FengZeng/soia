export const filterNetworkFilesForDisplay = <T extends { entryType: string; name: string }>(
  entries: T[],
  isDlna: boolean,
): T[] => {
  // DLNA supplies media titles in place of filenames.
  if (isDlna) return entries;
  return entries.filter(({ entryType, name }) => entryType === "dir" || !name.startsWith("."));
};
