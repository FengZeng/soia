// Match the offline AV to BV conversion in playback_source/bilibili.rs.
const archiveBvid = (digits: string): string | null => {
  const trimmed = digits.replace(/^0+/, "");
  if (!trimmed || trimmed.length > 16) return null;
  const aid = BigInt(trimmed);
  const limit = 1n << 51n;
  if (aid >= limit) return null;
  const alphabet = "FcwAPNKTMug3GV5Lj7EJnHpWsx4tb8haYeviqBz6rkCy12mUSDQX9RdoZf";
  let encoded = (aid | limit) ^ 23_442_827_791_579n;
  const id = Array.from("BV1000000000");
  for (const index of [11, 10, 3, 8, 4, 6, 5, 7, 9]) {
    id[index] = alphabet[Number(encoded % 58n)];
    encoded /= 58n;
  }
  return id.join("");
};

// Share and collection links need discovery in Core before a download
// can be associated with a specific video and part.
const bilibiliVideo = (source: string) => {
  if (!/bilibili\.com/i.test(source)) return null;
  let url: URL;
  try {
    url = new URL(source.trim());
  } catch {
    return null;
  }
  if ((url.protocol !== "https:" && url.protocol !== "http:") ||
    url.username || url.password || url.port ||
    !["www.bilibili.com", "bilibili.com", "m.bilibili.com"].includes(url.hostname)) return null;

  const path = url.pathname.replace(/^\/+|\/+$/g, "");
  const video = /^video\/(BV[A-Za-z0-9]{10}|av\d+)$/.exec(path)?.[1];
  if (!video) return null;
  const id = video.startsWith("av") ? archiveBvid(video.slice(2)) : video;
  if (!id) return null;

  let part = 1;
  for (const page of url.searchParams.getAll("p")) {
    const n = Number(page);
    if (/^\d+$/.test(page) && n > 0 && n <= 0xffff_ffff) part = n;
  }
  return { id, part };
};

export const bilibiliPartKey = (source: string): string | null => {
  const video = bilibiliVideo(source);
  if (!video) return null;
  const page = video.part === 1 ? "" : `?p=${video.part}`;
  return `https://www.bilibili.com/video/${video.id}${page}`;
};

export const bilibiliDownloadId = (source: string): string | null => {
  const video = bilibiliVideo(source);
  return video ? `bili.${video.id}.p${video.part}` : null;
};
