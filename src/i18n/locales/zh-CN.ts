/** Simplified Chinese messages. Add new translations to this locale module. */
export const locale = "zh-CN" as const;

import { LANGUAGE_SIMPLIFIED_CHINESE_OPTION } from "../../mock/settings";

export const messages: Record<string, string> = {
    Settings: "设置",
    Reset: "重置",
    Appearance: "外观",
    Language: "语言",
    English: "English",
    [LANGUAGE_SIMPLIFIED_CHINESE_OPTION]: "简体中文",
    Theme: "主题",
    "System (Auto)": "跟随系统",
    Light: "浅色",
    Dark: "深色",
    Graphite: "石墨",
    "Compact Mode": "紧凑模式",
    On: "开",
    Off: "关",
    Show: "显示",
    Editable: "可编辑",
    Hidden: "隐藏",
    Enable: "启用",
    Disable: "禁用",
    Error: "错误",
    Warn: "警告",
    Info: "信息",
    Debug: "调试",
    Trace: "跟踪",
    Automatic: "自动",
    Auto: "自动",
    Playback: "播放",
    "Playback Title": "播放标题",
    "Auto-Play Next": "自动播放下一个",
    "Stop receiving before casting to another device.": "请先停止接收投屏，再投放到其他设备。",
    "Casting stopped because the media stream was interrupted. Select the device to cast again.":
        "媒体流中断，投屏已停止。请重新选择设备继续投屏。",
    "Local playback unavailable": "本机暂时无法播放",
    "Unable to open media": "无法打开媒体",
    "Invalid address": "地址无效",
    "The cast stream was interrupted and local playback is unavailable. Retry to play on this device.":
        "投屏媒体流中断，本机也未能打开视频。点按“重试”在本机重新播放。",
    "Casting ended and local playback is unavailable. Retry to play on this device.":
        "投屏已结束，本机未能打开视频。点按“重试”在本机重新播放。",
    "Disable Subtitles": "禁用字幕",
    "Default Speed": "默认速度",
    "mpv Config File": "mpv 配置文件",
    "Optional mpv.conf file": "可选的 mpv.conf 文件",
    "Select mpv.conf": "选择 mpv.conf",
    "Seek Step": "跳转步长",
    "Audio / Subtitle Delay Slider Limit": "音频 / 字幕延迟拖动上限",
    "Skip Intro For New Videos": "新视频跳过片头",
    "Image Display Duration": "图片显示时长",
    Network: "网络",
    "Always Start at Root": "始终从根目录开始",
    "Multi-thread Download": "多线程下载",
    "Online Subtitles": "在线字幕",
    "Subtitle Languages": "字幕语言",
    "OpenSubtitles API Key (Optional)": "OpenSubtitles API 密钥（可选）",
    "SubSource API Key": "SubSource API 密钥",
    "Leave empty to use Soia's shared API key":
        "留空以使用 Soia 的共享 API 密钥",
    "Create a free key from your SubSource profile":
        "请从 SubSource 个人资料创建免费密钥",
    "Leave blank to search PATH for yt-dlp": "留空时自动在系统 PATH 中查找 yt-dlp",
    "Log path unavailable": "日志路径不可用",
    "Select yt-dlp executable": "选择 yt-dlp 可执行文件",
    "Open log file folder": "打开日志文件夹",
    "Select file": "选择文件",
    Tools: "工具",
    "Choose yt-dlp or a network service": "选择本地 yt-dlp 或网络服务",
    "Select a YtResolver server": "选择 YtResolver 服务器",
    "Press Enter to use this server.": "按回车选用此服务器。",
    "Access token": "访问令牌",
    "Enter token and press Enter": "输入令牌后按回车",
    "HTTP is unencrypted. Use HTTPS for tokens.": "HTTP 未加密，建议使用 HTTPS 传输令牌。",
    "Enter a LAN IPv4 address or hostname.": "请输入局域网 IPv4 地址或主机名。",
    "Cannot reach YtResolver. Check the server address and LAN connection.": "无法连接 YtResolver，请检查服务器地址和局域网连接。",
    "YtResolver timed out. Try again later.": "YtResolver 请求超时，请稍后重试。",
    "This server does not support YtResolver API v1.": "服务器不支持 YtResolver API v1。",
    "Server identity or authentication changed. Add it again to confirm.": "服务器身份或认证方式已变化，请重新添加并确认。",
    "YtResolver denied this device access.": "YtResolver 拒绝了此设备的访问。",
    "Enter a valid access token for this server.": "请输入该服务器的有效访问令牌。",
    "YtResolver has no usable default network route.": "YtResolver 没有可用的默认网络出口。",
    "Cannot access the system credential store.": "无法访问系统凭据存储。",
    "Server selected. Could not remove the old access token.": "已选用服务器，但无法删除旧的访问令牌。",
    "Cannot read or save resolver settings.": "无法读取或保存解析设置。",
    "Could not save resolver settings or remove the new access token.": "无法保存解析设置，也无法删除新写入的访问令牌。",
    "Resolver settings reset. Some access tokens may remain in system storage.": "解析设置已重置，系统凭据存储中可能仍有部分访问令牌。",
    "Other data was reset, but YtResolver settings and access tokens could not be cleared.": "其他数据已重置，但未能清除 YtResolver 设置及访问令牌。",
    "Could not complete factory reset.": "未能完成恢复出厂设置。",
    "Reset complete. Restart Soia manually to apply all changes.": "重置已完成，请手动重启 Soia 以应用全部更改。",
    "YtResolver request failed.": "YtResolver 请求失败。",
    "Replace the saved address and authentication for this instance?": "替换该实例已保存的地址和认证方式？",
    "Choose a video download tool (yt-dlp) in Settings.": "请在设置中选择视频下载工具（yt-dlp）。",
    "Select a YtResolver server in Settings.": "请在设置中选择 YtResolver 服务器。",
    "Check the YtResolver access token in Settings.": "请检查设置中的 YtResolver 访问令牌。",
    "YtResolver identity or API changed. Check the server in Settings.": "YtResolver 实例或协议已变化，请在设置中核对服务器。",
    "YtResolver only accepts public web pages.": "YtResolver 仅接受公开网页地址。",
    "YtResolver is preparing the extraction engine. Try again later.": "解析引擎正在准备，请稍后重试。",
    "Resolver or site is busy. Try again later.": "解析服务或站点繁忙，请稍后重试。",
    "The site requires verification for anonymous playback. Try again later.": "站点要求验证匿名访问，请稍后再试。",
    "The site requires sign-in. YtResolver only supports public media.": "该站点需要登录，YtResolver 仅支持公开媒体。",
    "This page is unavailable for anonymous playback.": "该网页暂不支持匿名播放。",
    "No compatible media streams were found.": "没有找到兼容的媒体流。",
    "YtResolver could not read this playlist.": "YtResolver 无法读取此播放列表。",
    "Media resolved, but playback was denied. Check the player and YtResolver network routes.": "解析成功，但无法访问媒体。请检查播放器和 YtResolver 的网络出口。",
    "YouTube denied access to the refreshed stream. Try reopening the video.": "刷新播放链接后仍无法访问 YouTube 媒体，请尝试重新打开视频。",
    "Could not open YtResolver media through the Soia media gateway.": "无法通过 Soia 本地媒体网关打开 YtResolver 解析的媒体。",
    "YtResolver could not extract this page.": "YtResolver 无法解析此网页。",
    "Video Download Tool (yt-dlp)": "视频下载工具（yt-dlp）",
    "Playlist Download Folder": "播放列表下载目录",
    "System Downloads folder": "系统下载文件夹",
    "Select playlist download folder": "选择播放列表下载目录",
    "Use the system Downloads folder": "恢复为系统下载文件夹",
    "Each playlist gets its own subfolder.": "下载时会为每个播放列表创建同名子文件夹。",
    "Could not save the download folder. Try again.": "无法保存下载目录，请重试。",
    "Playlist menu": "播放列表菜单",
    "Edit Playlist Name": "编辑播放列表名称",
    "Checking playlist…": "正在检查播放列表…",
    "Retry checking playlist": "重新检查播放列表",
    "Playlist downloaded": "播放列表已下载",
    "Downloading playlist": "正在下载播放列表",
    "Download playlist": "下载播放列表",
    "Download video": "下载视频",
    "Queued for download": "等待下载",
    "Downloading video": "正在下载视频",
    "Open containing folder": "打开所在文件夹",
    "Preparing download…": "正在准备下载…",
    "Merging audio and video…": "正在合并音视频…",
    "Downloading video…": "正在下载视频…",
    "Downloading audio…": "正在下载音频…",
    "Downloading…": "正在下载…",
    Downloading: "正在下载",
    Video: "视频",
    "Dismiss download error": "关闭下载错误提示",
    "Could not load this playlist.": "无法加载此播放列表。",
    "Could not download this video.": "无法下载此视频。",
    "Could not open the download folder.": "无法打开下载目录。",
    "Bilibili did not provide a downloadable recording.": "哔哩哔哩未提供可下载的视频。",
    "Interactive and multi-video Bilibili downloads are not supported.": "暂不支持下载哔哩哔哩互动视频或需要拼接多个片段的视频。",
    "Bilibili only provided a preview. Sign in with an account that has access to the full video and configure Browser Cookies in Settings.": "哔哩哔哩只提供了试看内容。请在浏览器中登录有完整观看权限的账号，并在设置中配置浏览器 Cookies。",
    "No combined video and audio format was found. Install FFmpeg alongside yt-dlp or on PATH to merge separate tracks.": "没有音画合一的格式。请将 FFmpeg 放到 yt-dlp 所在目录或加入 PATH，以便合并音视频。",
    "The video download was cancelled.": "视频下载已取消。",
    "The downloaded video could not be found.": "找不到已下载的视频。",
    "The downloaded file has changed.": "下载文件已发生变化，请重新下载。",
    "Could not verify the downloaded file.": "无法校验下载文件，请重新下载。",
    "Clear Playlist": "清空播放列表",
    "Delete Playlist": "删除播放列表",
    "Deleting this playlist cannot be undone.": "删除此播放列表后无法恢复。",
    "Unfinished downloads will be canceled.": "未完成的下载将被取消。",
    "Checking downloads…": "正在检查下载文件…",
    "Could not check downloads. Your files will be kept.": "无法检查下载文件。删除列表时将保留文件。",
    "Files kept for other playlists": "保留其他播放列表使用的文件",
    "Unavailable files skipped": "跳过不可用的文件",
    "Delete playlist only": "仅删除列表",
    "Delete playlist and files": "删除列表和文件",
    "Could not delete the playlist. Please confirm again.": "播放列表删除失败，请重新确认。",
    "Playlist deleted": "播放列表已删除",
    Close: "关闭",
    "Download settings": "下载设置",
    "Save to": "保存到",
    "Default folder": "默认目录",
    "Use default folder": "恢复默认目录",
    "Max resolution": "最高分辨率",
    Global: "跟随全局",
    "Applies to new downloads in this playlist.": "仅对此播放列表中新建的下载任务生效。",
    "Could not load download settings. Try again.": "无法加载下载设置，请重试。",
    "Could not open the folder picker. Try again.": "无法打开目录选择器，请重试。",
    "Could not save download settings. Try again.": "无法保存下载设置，请重试。",
    "Browser Cookies": "浏览器 Cookies",
    "macOS blocked access to browser cookies. In System Settings > Privacy & Security > Files & Folders, expand Soia and turn on the switch for your browser.":
        "macOS 已阻止读取浏览器 Cookies。请前往“系统设置 > 隐私与安全 > 文件和文件夹”，展开 Soia，打开对应浏览器的开关。",
    "Browser cookies could not be read. Check Browser Cookies in Settings, then try again.":
        "无法读取浏览器 Cookies。请检查设置中的“浏览器 Cookies”选项后重试。",
    "YouTube's JavaScript challenge failed. Check that yt-dlp can run Deno and that yt-dlp and yt-dlp-ejs are up to date.":
        "YouTube 的 JavaScript 验证失败。请确认 yt-dlp 能运行 Deno，并检查 yt-dlp 和 yt-dlp-ejs 是否为最新版本。",
    "Max Stream Resolution": "最高流媒体分辨率",
    "Preferred Video Codec": "首选视频编码",
    "Proxy Type": "代理类型",
    "Proxy Server": "代理服务器",
    "Log Level": "日志级别",
    "Log File": "日志文件",
    Experiments: "实验功能",
    "Wallpaper Mode": "壁纸模式",
    "mpv config change will take effect after restart. Restart now?":
        "mpv 配置更改将在重启后生效。现在重启吗？",
    Audio: "音频",
    Output: "输出设备",
    Passthrough: "直通",
    Rendering: "渲染",
    "Custom Shader": "自定义着色器",
    "Select one or more .glsl shader files.": "选择一个或多个 .glsl 着色器文件。",
    "Add Shaders": "添加着色器",
    Clear: "清除",
    "No shader files selected.": "未选择着色器文件。",
    "Use Multiple Shader": "使用多个着色器",
    "General Mode": "通用模式",
    "Anime Mode": "动漫模式",
    About: "关于",
    GitHub: "GitHub",
    Runtime: "运行环境",
    "Clear All Local Data": "清除所有本地数据",
    "No settings yet": "暂无设置",
    "Add configuration options to start customizing playback.":
        "添加配置选项以开始自定义播放。",
    "Remote Controller": "远程控制",
    "Control playback from a web browser on the same local network":
        "通过同一局域网中的浏览器控制播放",
    "Enable Remote Controller": "启用远程控制",
    "DLNA Receiver": "投屏接收（DLNA）",
    "Receiver name": "接收端名称",
    "Enter a name with 1–64 printable characters.": "请输入 1 至 64 个可显示的字符。",
    "Could not save the receiver name. Try again.": "无法保存接收端名称，请重试。",
    "Allow devices on the same local network to cast to this device":
        "允许同一局域网内的其他设备投屏到本机",
    "Discoverable as": "正在广播",
    "Starting DLNA discovery…": "正在启动 DLNA 广播…",
    "Receiving paused while casting to another device": "正在向其他设备投屏，已暂停接收",
    "Waiting for Soia to be in the foreground": "等待 Soia 回到前台",
    "Waiting for a local network": "等待连接局域网",
    "DLNA discovery failed. Retrying…": "DLNA 广播失败，正在重试…",
    "Could not load the receiver setting.": "无法读取投屏接收设置。",
    "Could not save the receiver setting. Try again.": "无法保存投屏接收设置，请重试。",
    "Available on local network": "已在局域网中可用",
    "Remote access is off": "远程访问已关闭",
    paired: "个已配对设备",
    "Disconnect all": "断开全部设备",
    "Preparing…": "准备中…",
    "Show QR Code": "显示二维码",
    "Online subtitle providers": "在线字幕提供商",
    "Clear Cache": "清除缓存",
    "Clearing...": "清除中...",
    Retry: "重试",
    "Open Folder": "打开文件夹",
    Browse: "浏览",
    Unavailable: "不可用",
    Missing: "缺失",
    "Select shader": "选择着色器",
    "Anime Mode: Auto-detect anime videos and apply shaders only for anime.":
        "动漫模式：自动检测动漫视频，仅对动漫应用着色器。",
    "General Mode: Selected shaders will be applied to all videos.":
        "通用模式：所选着色器将应用于所有视频。",
    "Passthrough active": "直通已启用",
    "Selected output unavailable": "所选输出设备不可用",
    "Passthrough unavailable": "直通不可用",
    "Audio output unavailable": "音频输出不可用",
    "The selected yt-dlp file does not exist or is unavailable.":
        "所选 yt-dlp 文件不存在或不可用。",
    "Enter a valid proxy server, for example 127.0.0.1:7890.":
        "请输入有效的代理服务器，例如 127.0.0.1:7890。",
    "Updating...": "更新中...",
    Update: "更新",
    "Installing...": "安装中...",
    "Checking for update... 0%": "正在检查更新... 0%",
    "Installing update...": "正在安装更新...",
    "New version is available!": "有新版本可用！",
    "Success": "成功",
    "Failed": "失败",
    "Set as default": "设为默认应用",
    "Resetting...": "重置中...",
    "Remove shader": "移除着色器",
    "Close QR code": "关闭二维码",
    "Scan to connect": "扫描以连接",
    "Use a phone on the same local network.": "使用同一局域网中的手机。",
    "seconds remaining": "秒后过期",
    "No downloaded subtitles to clear.": "没有可清除的已下载字幕。",
    "Unable to read current default app associations.":
        "无法读取当前默认应用关联。",
    "Soia is now the default app for checked media extensions.":
        "Soia 已成为所选媒体扩展的默认应用。",
    "Some extensions could not be updated automatically.":
        "部分扩展无法自动更新。",
    "Default app was not updated for all checked extensions.":
        "并非所有所选扩展都已更新默认应用。",
    "Failed to set Soia as the default media app.":
        "设置 Soia 为默认媒体应用失败。",
    "Default media app detection is only available on macOS.":
        "默认媒体应用检测仅适用于 macOS。",
    "Unable to detect current default app associations.":
        "无法检测当前默认应用关联。",
    "Default media app detection is unavailable on this system.":
        "此系统无法进行默认媒体应用检测。",
    "Soia is already the default app for checked media extensions.":
        "Soia 已是所选媒体扩展的默认应用。",
    "Some media extensions are not currently handled by Soia.":
        "部分媒体扩展当前未由 Soia 处理。",
    "Factory reset will erase local history, playlists, settings, and network records. UUID will be kept. Continue?":
        "恢复出厂设置将删除本地历史记录、播放列表、设置和网络记录，但会保留 UUID。是否继续？",
    "Factory Reset": "恢复出厂设置",
    "Reset and Restart": "重置并重启",
    "Reset and Reload": "重置并重新加载",
    Cancel: "取消",
    "Wallpaper Mode change will take effect after restart. Restart now?":
        "壁纸模式更改将在重启后生效。现在重启吗？",
    "Restart Required": "需要重启",
    "Restart now": "立即重启",
    Later: "稍后",
    "Update installed. Restart now to apply the new version?":
        "更新已安装。现在重启以应用新版本吗？",
    Home: "主页",
    History: "历史记录",
    "Choose Files": "选择文件",
    "Tap to choose videos to play": "点击选择要播放的视频",
    "Drag & drop videos to play, or click to browse files":
        "拖放视频即可播放，或点击浏览本地文件",
    "Select one or multiple videos from your device.":
        "可以选择单个或多个视频文件。",
    "Selecting multiple files creates a Playlist automatically.":
        "选择多个文件会自动创建播放列表。",
    "Use the Playlist button in the top-left corner to view or edit it.":
        "使用左上角的播放列表按钮查看或编辑。",
    "Move your cursor to the right side of the window and click to view or edit it.":
        "将光标移到窗口右侧并点击即可查看或编辑播放列表。",
    "No recent plays": "暂无播放记录",
    "Open a file to start building your playback history.":
        "打开文件以开始记录播放历史。",
    "Collapse": "收起",
    Expand: "展开",
    Resume: "继续播放",
    "Unpin history item": "取消固定历史记录",
    "Pin history item": "固定历史记录",
    "Unpin from top": "取消置顶",
    "Pin to top": "置顶",
    "Remove history item": "移除历史记录",
    "Network Connections": "网络连接",
    "Back to network connections": "返回网络连接",
    Online: "在线",
    "Not configured": "未配置",
    User: "用户",
    Anonymous: "匿名",
    "Edit connection": "编辑连接",
    "Delete connection": "删除连接",
    "No connections": "暂无连接",
    "Scan for devices or add a connection manually.":
        "扫描局域网设备，或手动添加连接。",
    "Parent folder": "上级文件夹",
    Folder: "文件夹",
    "Empty folder": "文件夹为空",
    "No files found for this location.": "此位置未找到文件。",
    Loading: "加载中",
    "Folder path": "文件夹路径",
    "Back to Network Home": "返回网络首页",
    "Go to parent folder": "返回上级文件夹",
    "Show hidden path folders": "显示隐藏的路径文件夹",
    Scan: "扫描",
    "Scanning…": "扫描中…",
    Refreshing: "刷新中",
    Refresh: "刷新",
    "Add connection": "添加连接",
    New: "新建",
    "Sort connections": "排序网络连接",
    Newest: "最新加入",
    "Sort network entries": "排序网络条目",
    "Alphabetical (A–Z)": "按字母排序（A–Z）",
    "Alphabetical (Z–A)": "按字母排序（Z–A）",
    "Date added (newest)": "按添加日期（最新）",
    "Date added (oldest)": "按添加日期（最早）",
    "Opening connection...": "正在打开连接...",
    "Delete Connection": "删除连接",
    Edit: "编辑",
    Add: "添加",
    Connection: "连接",
    connection: "个连接",
    connections: "个连接",
    Delete: "删除",
    "Deleting...": "删除中...",
    Deleting: "删除中",
    "this connection": "此连接",
    Protocol: "协议",
    Name: "名称",
    "Optional (auto fill)": "可选（自动填充）",
    Host: "主机",
    "Share (optional)": "共享（可选）",
    "Leave empty to browse shares": "留空以浏览共享目录",
    Port: "端口",
    Username: "用户名",
    Password: "密码",
    Group: "组",
    Optional: "可选",
    "Default Path": "默认路径",
    "Content Path": "内容路径",
    "Device URL": "设备 URL",
    "Server URL": "服务器 URL",
    Saving: "保存中...",
    "Saving...": "保存中...",
    Save: "保存",
    Create: "创建",
    Connected: "已连接",
    "SMB host is required": "必须填写 SMB 主机",
    "FTP host is required": "必须填写 FTP 主机",
    "DLNA device URL is required": "必须填写 DLNA 设备 URL",
    "Server URL is required": "必须填写服务器 URL",
    "Connection draft is not ready": "连接草稿尚未准备好",
    "Failed to save connection": "保存连接失败",
    "Failed to create connection": "创建连接失败",
    "Failed to delete connection": "删除连接失败",
};

export const translateDynamic = (text: string): string | undefined => {
    const items = text.match(/^(\d+) items?$/);
    if (items) return `${items[1]} 项`;

    const timeLeft = text.match(/^(\d+:\d{2}(?::\d{2})?)\sleft$/);
    if (timeLeft) return `剩余\u00a0${timeLeft[1]}`;

    const failedDownloads = text.match(/^(\d+) of (\d+) videos could not be downloaded\.(.*)$/s);
    if (failedDownloads) {
        const detail = failedDownloads[3].trim();
        return `${failedDownloads[2]} 个视频中有 ${failedDownloads[1]} 个下载失败。${messages[detail] ?? detail}`;
    }

    const trashDownloads = text.match(/^Also move (\d+) downloaded files? to Trash$/);
    if (trashDownloads) return `同时将 ${trashDownloads[1]} 个下载文件移到废纸篓`;

    const trashFailed = text.match(/^(\d+) files? could not be moved to Trash\.$/);
    if (trashFailed) return `有 ${trashFailed[1]} 个文件未能移到废纸篓。`;

    const fileNotFound = text.match(/^File not found: (.+)$/);
    if (fileNotFound) return `文件未找到：${fileNotFound[1]}`;

    const shaderOrder = text.match(/^Shader order (\d+)$/);
    if (shaderOrder) return `着色器顺序 ${shaderOrder[1]}`;

    const collapse = text.match(/^Collapse \((\d+)\)$/);
    if (collapse) return `收起（${collapse[1]}）`;

    const showAll = text.match(/^Show all \((\d+)\)$/);
    if (showAll) return `显示全部（${showAll[1]}）`;

    const passthroughCodec = text.match(/^([A-Za-z0-9_-]+) passthrough active$/);
    if (passthroughCodec) return `${passthroughCodec[1].toUpperCase()} 直通已启用`;

    const cleared = text.match(/^Cleared (\d+) file(?:s)? \((.+)\)\.$/);
    if (cleared) return `已清除 ${cleared[1]} 个文件（${cleared[2]}）。`;

    const versionAvailable = text.match(/^Version (.+) is available!$/);
    if (versionAvailable) return `版本 ${versionAvailable[1]} 可用！`;

    const notDefaultForMore = text.match(/^Not default for: (.+), \+(\d+) more\.$/);
    if (notDefaultForMore) {
        return `尚未关联：${notDefaultForMore[1]}，另外 ${notDefaultForMore[2]} 个。`;
    }

    const notDefaultFor = text.match(/^Not default for: (.+)\.$/);
    if (notDefaultFor) return `尚未关联：${notDefaultFor[1]}。`;

    const updateProgress = text.match(/^Downloading update\.\.\. ?(\d+)?%?(.*)$/);
    if (updateProgress) {
        const percent = updateProgress[1] ? ` ${updateProgress[1]}%` : "";
        return `正在下载更新...${percent}${updateProgress[2]}`;
    }

    return undefined;
};
