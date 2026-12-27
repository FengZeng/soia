# Soia 播放诊断日志

本地诊断文件位于应用日志目录，与 `soia.log` 同目录。分析播放问题优先读取 `playback.jsonl`，结合出现问题的大致时间和症状定位会话。当前只在本机记录。

每个文件上限 10 MiB，启动时和写满后轮转，最多保留三份历史文件。多个实例使用独立编号。异常退出后可查找 `playback.prev.jsonl`。原有 `soia.log` 供补充排查，可能包含媒体标题等信息。

## 分析顺序

1. 按 `run_id` 分组，组内按 `seq` 排序，使用 `mono_ms` 计算时间差。先看 `playback.summary`，对仍在播放或意外中断的会话查看最近的 `playback.sample` 和状态事件。
2. 通过 `session` 和 `cycle` 还原全过程。检查 `stage`、`result` 和 `reason`，再定位首次异常与后续恢复。切换到 B 时，A 可能仍在播放。准备 B 失败只结束 B。
3. 区分命令、播放器响应和最终结果。例如 `command.accepted` 只表示命令被接受，Seek 实际落点看 `seek.completed.position_s`。例如 `mpv.signal` 出现 `vulkan_decode_queue_unsupported`，随后选择 VideoToolbox 并到达 `playback.ready`，说明该探测错误未阻止启动。
4. 给出结论时引用 `run_id` 和 `seq`。说明直接证据、推测和缺失的数据。序号不连续时检查轮转文件。磁盘队列满时另写 `diagnostics.dropped`，仅包含版本、时间、级别和丢失条数等写入器信息。缺少结束记录时，保留结果未知的可能。

## 从 JSONL 找到原始日志

用 `run_id` 和 `seq` 精确匹配 `soia.log` 中的 `[soia::diagnostics]` 行。例如在同一次运行中搜索 `run_id=<uuid> seq=89 `，保留末尾空格以免匹配到 890。关联行包含相同的 `mono_ms`、事件名和可用的 `session`、`cycle`、`generation`、`entry_id`、`seek_id`。反查 JSONL 也用这两个键。

启动、打开、就绪、倍速变化、缓冲、Seek、结束、摘要和告警等关键事件有对应行。普通采样和逐帧消息不做双写。文本日志受文件级别控制，两边的队列和轮转相互独立。缺失对应行时可查相邻标记和历史文件。原始 mpv 日志来自独立线程，相邻只说明时间接近。先核实会话、条目和轮次，尤其注意新旧媒体并存、重试和重播。

## Schema 1

每行是一个 JSON 对象。常规事件包含 `schema`、`event`、`level`、`ts`（UTC）、`run_id`、`seq` 和 `mono_ms`（本次运行内的单调时钟）。时间后缀 `_ms` 为毫秒，`_s` 为秒，`_kbps` 为千比特每秒，`download_bytes_per_sec` 为字节每秒。缺失值或 `null` 表示未获得数据，保留数值 0 的含义。解析器应忽略未知字段和事件。

| 关联字段 | 用途 |
| --- | --- |
| `run_id` | 一次播放器运行。首条事件记录系统、架构、Soia、mpv 和 FFmpeg 版本 |
| `session`, `cycle` | 一次逻辑播放和重播轮次。保留打开状态的文件到达 EOF 后再次 Seek 时增加轮次 |
| `generation`, `continuation_of` | 一次加载尝试与重试的上一次尝试。自动重试沿用原会话 |
| `entry_id` | mpv 播放条目。播放列表重定向可产生多个条目。独立日志线程的 `mpv.signal` 可能先到，用同一运行的条目 ID 关联 |
| `client_id`, `command_id` | 一对命令请求和结果。延迟返回的结果不绑定当前媒体 |
| `request_id`, `playback_session_id`, `cast_id` | 加载请求、播放快照和投屏会话的运行内别名 |

| 排查场景 | 关键事件和指标 |
| --- | --- |
| 启动慢 | `playback.requested` → `resolver.*` → `source.prepared` → `playback.committed` → `media.opening` → `media.loaded` → `playback.ready`。部分来源跳过解析。摘要中的 `startup_ms` 从请求计至首次就绪。准备阶段可能包含解析耗时，避免重复相加。`load_ms` 从打开计至加载完毕，`ready_ms` 从加载完毕计至 mpv 的首次 PLAYBACK_RESTART。就绪时仍可能处于暂停状态，屏幕首帧时间未知 |
| 卡顿 | `buffering.started` 和 `buffering.ended` 记录缓存等待。就绪时立即采样，前 30 秒每 5 秒一次，之后每 30 秒一次，缓冲时每 2 秒一次。普通暂停期间停止周期采样。Seek、缓冲的开始与结束及媒体结束时额外采样。检查 `playback.sample` 中的缓存余量、下载速度、丢帧数及可用的音视频分轨数据 |
| 网络 | `gateway.wait` 表示主动等待源可用。网关保留前 6 次请求、每次 Seek 新读取的首次响应以及慢响应、失败和音频回退。`gateway.range` 重点保留起始段、慢首字节、失败和续传。`gateway.range_recovery` 记录回退、重连或重试耗尽。网关计数仅覆盖已接入诊断的 HTTP 请求 |
| Seek | `seek.started`、`seek.superseded` 和 `seek.completed` 按 `seek_id` 关联。`intent` 对应最近一次实际分派的 Seek，mpv 可合并多个命令，自发 Seek 可能没有命令 |
| 解码和输出 | `media.output` 记录音视频格式、输出、尺寸与 HDR。`decoder.selected`、`decoder.fallback` 记录实际观察到的变化。`mpv.signal` 仅记录已知信号。读取错误和跳到末帧的信号可在下一次 Seek 后再次记录，其他探测信号每条目每类一次。Android 还记录 `surface.*` |
| 丢帧与音画同步 | 从摘要的 `av_desync_count`、`max_abs_avsync_ms` 和 `dropped_frames` 开始。对照 `mpv.signal.reason=av_desync` 附近的采样，按倍速、暂停、Seek、缓冲、解码器变化分段 |
| 中断与恢复 | `playback.interrupted`、`playback.retrying`、`playback.recovered` 关联跨尝试恢复。`media.end` 只表示单个条目的结束。结合 `cast.changed` 和 `output` 区分本地、投屏镜像和接收端。`mirror.failed` 只说明本地镜像失败 |
| 提前结束 | `media.end.synthetic=true` 表示播放器保留文件打开，事件由 `eof-reached` 推导。对比 `position_s` 和 `duration_s` 时考虑到 mpv 可能未发出最后一次位置通知。投屏时本地镜像的进度与接收端不同，接收端进度见 `cast.changed.receiver_position_s` |
| 结果 | `playback.summary.result` 区分 `ended`、`interrupted`、`stopped`、`superseded`、`cancelled` 和 `failed`。摘要包含最后阶段、位置、缓冲时长和重试计数 |

## 渲染与同步采样

- `playback.sample.speed` 记录播放器实际倍速，包含打开媒体时已生效的倍速。`trigger=speed_changed` 标记观测到的新倍速，该点之前的区间通常属于上一倍速。`source_fps` 来自 mpv 的 `container-fps`。这些字段和摘要保留最近的有效值。源帧率乘以倍速可用于估计输出需求，不能据此认定丢帧原因。
- `display_fps` 按 `display_fps_source` 区分 mpv 报告值（`mpv`）、系统标称模式（`system_mode`）、mpv 估计值（`mpv_estimated`）。macOS 在初始化和显示配置变化时提供 `display_mode_fps` 与 `display_max_fps`。后者仅为上限。可变刷新率或自定义输出下可能只有上限，此时保留空读数。以上数值都不能证明实际呈现帧率。
- `decoder_frame_drop_count` 为解码器计数器，摘要 `last_decoder_frame_drop_count` 为最近有效读数。只在就绪、周期采样和音画不同步时异步读取，Seek 可重置计数，不能与本轮累计丢帧直接相加。
- `frame_drop_count` 为当前 mpv 读数，`dropped_frames` 为本轮累计。`dropped_frames_delta` 和 `sample_interval_ms` 只比较相邻且都取得读数的采样点。稳定播放时可用增量乘 1000 除以非零区间毫秒数估计每秒丢帧。首个点、跨缺失值或跨条目不计算增量。期间若发生未观测的计数器重置，累计值可能偏低。
- `avsync_ms` 保留 mpv 的 `avsync` 符号，单位换算为毫秒。`max_abs_avsync_ms` 是已采集偏差绝对值的最大值，不代表连续监测峰值。出现音画不同步警告时立即记录 `mpv.signal`，同一条目每 5 秒最多一次，摘要统计保留的告警数。匹配到当前会话时请求 `trigger=av_desync` 采样。偏差来自随后一次读数，可能已经恢复。
- 常规属性异步读取，每个播放器只保留一组待完成的采样。新边界到达时保留已收到的数据，忽略过期回复。Seek 前和卸载前单独保留计数，避免重置或属性失效。测速锁忙时速率为 `null`，可用窗口内未收到数据时为 0。

## 网关、读流错误与 EOF

- `gateway.failed.status` 只表示上游 HTTP 状态。若 `status=null`、`gateway_status=502`，表示未取得有效上游响应，本地网关选择向播放器返回 502。已经发送响应头的分段连接失败时不补写 502。通过 `track`、`range_start`、`seek_id` 定位请求。
- `error_kind` 和 `last_retry_reason` 是受限分类。单次逻辑读取的 `retry_count`、`retry_delay_ms` 包括分段探测与普通读取回退中的实际重试次数和安排的等待毫秒数。重试后成功也会记录。延迟通常已计入 `headers_ms`，多个读取可能并行。摘要的 `gateway_retry_count`、`gateway_retry_delay_ms` 与播放级重试 `retry_count` 分开。
- `mpv.signal.reason` 可出现 `http_bad_gateway`、`seek_failed`、`demux_resync`、`partial_file`、`packet_read_failed` 和 `seek_last_frame`。摘要的 `mpv_signals` 按类别去重。信号受 mpv 输出级别影响，`observed_seek_id` 仅指处理信号时正在进行的 Seek。单条读流告警不足以证明播放中断或文件损坏。
- 有已知时长的非直播内容若在远离片尾的用户 Seek 尚未完成时结束，或重启后 5 秒内没有确认进度且出现跳到末帧、读取失败后过早结束等证据，记录 `playback.unexpected_eof`。远离片尾且刚出现读流错误也可触发。摘要给出 `result=interrupted`、`reason=unexpected_eof`、`eof_evidence` 及可关联的 `eof_seek_id`。保留 `media.end.mpv_reason` 和 `synthetic`。这是诊断推断，播放器结束、重试和恢复策略保持不变。

## Seek 诊断

在同一 `run_id`、`session` 和 `cycle` 下，以 `seek_id` 关联命令意图、网关读取、采样和完成事件。命令分派时即预留 ID，因此网关事件可以早于 `seek.started`，合并或拒绝的命令可能留下编号间隔。旧连接持续预取不会归到新 Seek。

- `seek.completed` 表示收到 mpv 的 PLAYBACK_RESTART。`landing` 区分 `on_target`（目标误差不超过 2 秒）、`adjusted`（符合时间线调整）、`mismatch`、`internal`（缺少用户意图）和 `unknown`（位置不可用）。`position_error_s` 始终相对原始目标。
- 非暂停、非缓冲且观察到落点附近向前推进 0.05 到 5 秒时，记录一次 `seek.resumed`。跳到末帧不作为恢复依据。下一次用户 Seek 或本轮结束时仍无证据则记录 `seek.unconfirmed`，暂停时可能完全正常。内部 Seek 不覆盖待确认的用户 Seek。
- 从原生 SEEK 开始等待满 5 秒，最多记录一次 `seek.timeout`。被新 Seek 覆盖时记录 `seek.superseded`，其他未完成情况记录 `seek.aborted`。超时后仍可收到重启或恢复证据。
- `intent.mode` 区分绝对和相对定位。`hr_seek` 是 mpv 配置的精确定位策略，`default` 是有效配置。只有匹配到当前条目和目标位置的精确定位日志时才记录 `hr_seek_observed=true` 和 `hr_seek_target_s`。日志稍晚到达时用 `seek.hr_observed` 补充同一 `seek_id`。缺少证据时为 `null`，不能推断未执行精确定位。
- `position_error_s` 为重启时观察到的位置减去命令目标，正值表示超过目标。mpv 输出明确的时间线调整记录且能匹配到本次请求时，`mpv_target_s` 与 `mpv_adjusted_target_s` 保留调整前后的位置。未打开相应 mpv 调试级别时这两个字段可能为空。
- `trigger=seek_start` 的丢帧数取自命令分派前。`trigger=seek_end` 读取重启后的计数。缓存内跳转复用的连接可以继续贡献本轨下载速率，直到新读取器收到数据。旧连接不会计入本次 Seek 的 `gateway_reads` 或首字节耗时。
- `target_in_cache` 来自 Seek 开始时最近一次观测到的可定位缓存区间。`gateway_reads` 是分派到重启期间新建的 HTTP GET 读取数，只覆盖经过本机媒体网关的请求。
- `cache_hit` 和 `network_required` 是推断值。目标在缓存内且未观察到新读取时推断命中。目标在区间外时计为未命中，此时若还有新读取则推断需要网络。只有缓存范围或只有读取记录无法确定网络需求时保留 `null`。目标在缓存内却出现新读取时两项均保留 `null`。
- `gateway.first_byte` 记录从网关接收该 GET 到收到首个非空数据块的时间，包含可能的源等待。完成事件汇总已观测到的 `video_ttfb_ms` 和 `audio_ttfb_ms`。响应头耗时单独见 `gateway.response.headers_ms`。各轨请求可能重叠，避免将它们相加当成 Seek 总耗时。

### Seek 时间分段

按同一 `run_id`、`session`、`cycle`、`seek_id` 分组，读 `seq` 最大的完整 `timing` 对象。完成、恢复、超时、被覆盖和中止事件都保留当时已知的时间点。mpv 日志线程稍晚报告的证据会在重启后 2 秒内通过 `seek.timing_updated` 补充。旧版日志可能没有该对象。

- `basis=command` 时，`command_seq` 指向后端的 `command.requested`，其 `mono_ms` 即 `origin_mono_ms`。不含 UI 输入和 IPC 耗时。`basis=native_seek` 表示没有用户命令，以原生 SEEK 为起点，例如重连后的内部定位。
- 其余 `*_ms` 均为距起点的毫秒偏移。用两个点相减计算阶段间隔，不能相加。`dispatch_ms` 为命令分派，`seek_start_ms` 为收到原生 SEEK，`restart_ms` 为 PLAYBACK_RESTART。原有 `seek.completed.elapsed_ms` 仍只统计原生 SEEK 到 PLAYBACK_RESTART。
- `video_request_ms`、`audio_request_ms` 为本机网关接收对应 GET 的时间，可早于原生 SEEK。`video_first_byte_ms`、`audio_first_byte_ms` 为观察到首个数据块的时间。同轨并发时配对最先收到数据的 GET。用 Seek 内的 `read_id` 关联 `gateway.read_started`、`gateway.response` 和 `gateway.first_byte`。开始与首字节事件的 `offset_ms` 使用相同起点，`ttfb_ms` 只计单个 GET。
- `timeline_done_ms` 为外层 timeline 报告定位完成，`first_frame_ms` 为 mpv 报告首帧已显示的时间，不含物理屏幕反馈。`resumed_ms` 为首次确认用户 Seek 后进度向前推进，包含可能的暂停等待。用 `playback.recovered` 判断重连结果。
- 各线程独立上报，极近的观测点可能乱序。启用诊断且文件级别为 Info 时会额外订阅有关 mpv 模块的详细消息，文本输出仍按原级别过滤。缓存命中、无视频、无 timeline、级别过滤或无法匹配目标时，缺少证据的字段保留 `null`，不要填 0 或用重启时间代替首帧。

## 摘要字段

| 字段 | 统计口径 |
| --- | --- |
| `source_wait_ms` | 实际等待源可用的累计墙钟时间，多个请求同时等待的区间只计一次。启动阶段的等待已包含在加载耗时内 |
| `seek_count`、`seek_completed_count` | 观察到的 Seek 开始次数和完成次数，连续操作可能覆盖尚未完成的定位 |
| `user_seek_count`、`seek_resumed_count`、`seek_unconfirmed_count` | 带命令意图的原生 Seek 次数、确认已继续推进的次数、重启后未能确认进度的次数 |
| `seek_wait_ms`、`seek_wait_max_ms` | 所有已经结算的 Seek 等待总量与最长等待，含被覆盖及中止的等待 |
| `seek_timeout_count`、`seek_superseded_count`、`seek_superseded_max_ms`、`seek_aborted_count` | 超时次数可能与成功、覆盖或中止重叠。最长被覆盖等待可揭示长时间卡住后再次操作的情况 |
| `seek_mismatch_count`、`seek_position_error_max_s` | 落点偏差异常次数及相对命令目标的最大绝对误差 |
| `seek_avg_ms`、`seek_max_ms` | 仅统计从 SEEK 到 PLAYBACK_RESTART 的完整配对。没有完成事件时为 `null` |
| `seek_cache_hit_count`、`seek_cache_miss_count`、`seek_cache_unknown_count` | 三者之和等于完成次数。缺少证据时计入 unknown |
| `playing_ms`、`paused_ms` | 本地播放器就绪后的墙钟时间。播放时长扣除暂停、Seek、缓冲和重新加载，暂停与缓冲重叠时计为暂停。倍速不改变墙钟时间 |
| `dropped_frames` | 根据采样的 mpv `frame-drop-count` 累计，处理重置和重播基线。无有效读数时为 `null` |
| `decoder_probe_failures` | 观察到的硬件解码探测失败原因，按类别去重。结合 `hwdec` 和 `result` 判断最终是否可播放 |

## 接入与隐私

`src-tauri/src/diagnostics` 负责会话、事件、采样策略和指标。宿主创建每个播放器的 `PlaybackDiagnostics`，传入版本与非阻塞写入回调。回调在时间线锁内执行，只应入队，不能回调诊断模块。文件目录、异步写入、轮转和平台调用都在模块外。

新增事件应使用稳定的分类、枚举和带单位的数值。客户端标识只保留本次运行内的别名。禁止写入媒体名称、路径、URL、请求头、服务器地址、完整命令、任意错误文本或原始 mpv 日志。结构化日志仍包含时间、设备环境和操作记录。
