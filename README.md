# Live Voice · PCS 原生插件 v2

`live-voice` 只注册一个持续动作 `converse`。默认使用合成流或单声道 PCM 文件回放。开启实时输入后，由宿主绑定外部媒体端点。插件不访问麦克风和扬声器。宿主通过独立的 Rust SDK 签发动作、更新投影、接收低可信观察和增量效果。内核、宿主和 IPC 都无需理解供应商的音频格式。

## 离线体验

**Windows 测试包** 在解压目录运行 `Start.cmd`，等示例实例启动后，打开第二个 PowerShell 窗口并进入同一目录。需要 Python 3.10 或更高版本管理本机授权。先按发布包说明独立核对归档与清单的 SHA-256。以下命令仅用于已核验的可信包。

```powershell
$cli = ".\plugin-kit\pcs_plugin.py"
$cfg = ".\instance\config"
$package = ".\plugin-kit\live-voice.pcsp"
$hash = (Get-FileHash -Algorithm SHA256 $package).Hash.ToLowerInvariant()
python -B $cli inspect $package
python -B $cli --config $cfg install $package --sha256 $hash
python -B $cli --config $cfg enable voice --trust-code --sha256 $hash --arena public --observe --action converse --resource converse=speech
python -B $cli --config $cfg list
```

安装只保存代码，启用只把能力加入可选目录。确认 `last_status` 中该实例就绪。经委托人验证的输入才有资格启动语音动作，是否选择由 PCS 仲裁。离线模型无需从自然语言中选中插件。需要确定性验证时，可使用下文的源码联调测试。停用命令为 `python -B $cli --config $cfg disable voice`。

**权限** `--resource converse=speech` 显式授予当前场域中受仲裁的语音资源。`--observe` 允许提交无身份的转写和不确定性提示。可根据实际需要在启用命令中追加 `--project style`、`--project mood`、`--project goals`、`--project memories`、`--project decisions`。只授予允许发给当前供应商的投影。任意受信原生代码仍持有系统用户的进程权限。

**模式** 不指定配置时使用 `replay-moss`。为启用命令追加 `--settings .\voice.json` 可更换模式，例如第二次回放可用以下文件。

```json
{"provider":"replay-gpt","record_dir":"D:/pcs-voice-records"}
```

`record_dir` 可省略。若开启，请事先创建本人独占的目录，使用绝对路径。每个动作只新建自己的 `<task>.pcm` 和 `<task>.jsonl`。PCM 文件只含已模拟播放的回复样本，日志说明采样率、确认的区间、估计字幕及收尾结果。两者都可能含私密回复，请按场域妥善保管。撤销和进程终止可能留下不完整的记录，缺少 `finish` 时不得认定正常结案。

两种离线模式都在内存中运行真正的 WebSocket 分帧与供应商编解码。测试端交换合成方波和脚本转写，不读取设备、凭据，也不发出网络请求。默认输入为 60 帧合成样本和 5 帧尾静音，每帧 20 ms。MOSS 脚本播完第一段，在第二段中途打断，只回报该段未完成队首的已播时长。GPT 脚本用转写增量和 PCM 输出验证估计字幕。脚本对动态信息的响应只能验证传输和时序。

## 受管设置与音色

通过委托人鉴权后，在 WebUI 的插件实例设置 → 语音会话 → 运行模式选择服务与音色。也可写入 CLI 设置文件或访问 `/api/v1/plugins/instances/voice/settings`。每家服务有独立下拉框和可选 ID。**ID 优先，清空 ID 后恢复下拉选择**。仅填写当前服务的字段，保存后在新会话生效。离线模式验证相同的请求与回执，不合成所选人声。

| 服务 | 下拉选择 | 已获授权的其他音色 |
|---|---|---|
| GPT-Live 1.1 | `voice` 默认 `marin`，普通话可试 `bailin` 或 `tanyang`。可选名称见[清单](manifest.json)与[语言和口音表](https://developers.openai.com/api/docs/guides/live-conversations#voice-options) | `gpt_voice_id` 填当前 OpenAI 项目的[自定义音色 ID](https://developers.openai.com/api/docs/guides/custom-voices)，形如 `voice_123`，最多 128 个字符 |
| MOSS-Live 1.1 | `moss_voice` 可选 `服务默认`、`暖暖`（女声）、`沐沐`（男声）。未配置时保留服务默认 | `moss_voice_id` 填账号[音色列表](https://platform.moss.cn/docs/reference/voices-list)返回的 `data[].id`，最多 256 个字符。显示名称与 ID 不通用 |

两个 ID 字段接受 ASCII 字母、数字、下划线和连字符。请勿填写 API 密钥、路径、网址或录音。音色注册、授权和素材许可由服务商单独管理。插件不注册音色，不会把 `input_pcm` 当作音色样本。

- [GPT 主 WebSocket](https://developers.openai.com/api/reference/resources/live/primary-websocket) 在首帧 `session.start.session.audio.output.voice` 中使用内置名称字符串或自定义对象 `{"id":"voice_123"}`。若 `session.started` 回显音色且不匹配则终止。
- [MOSS 实时会话](https://platform.moss.cn/docs/reference/moss-live/) 在 `session_attached` 后才发送 `{"action":"change_voice","voice_name":"<ID>"}`，等待 `voice_changed.data.name` 与 ID 一致后再投影与启用音频。两种预设映射到官方 ID，服务默认省略切换。确认失败或握手超时即停止，不回退成其他音色。

离线设置示例分别为 `{"provider":"replay-gpt","voice":"bailin"}`、`{"provider":"replay-moss","moss_voice":"暖暖"}`。使用自定义 ID 时无需同时指定下拉值。

可通过控制面上传插件专用密钥与单声道 16 kHz PCM16LE（至多 10 MiB），用返回的引用分别填写 `credential_file` 和 `input_pcm`。更换供应商需更换密钥。上传不会启动语音会话。确认保存才切换实例代次，保存后请核对实际状态。离线实例拒绝激活云端模式。CLI 设置中的本地路径保留在本机，控制面不能选择路径或调整 `record_dir`。

## 实时媒体端口

在插件设置中开启「实时媒体端口」，或设 `"realtime":true`。仅对协商并授权 `media.v1` 的实例有效，语音资源仍需单独授权。云端需在线实例与插件专用凭据。文件回放与实时输入互斥，切换时移除 `input_pcm` 和 `record_dir`。实时模式不写音频、会话记录或凭据。离线联调用 `{"provider":"replay-gpt","realtime":true}` 或 `replay-moss`，回复、转写和委派均由内存中的模拟对端产生。

1. 宿主在执行时绑定一次性 `media_session`。公开动作只接受可选 `instruction`，模型不能选择会话。绑定缺失、权限不足或配置不符时，在打开计费连接前拒绝。
2. 模型握手完成、首批投影已发送后，插件才发 `ready`。双方使用 `Port(channel="media.v1", id=0)`。JSON 头含 `op` 和 `session`。每个 `pcm` 包携带从 1 开始、按方向独立递增的 `seq` 和 640 字节二进制负载，即 20 ms 的单声道 16 kHz PCM16LE。MOSS 下行先做有状态低通滤波再按 3:1 降采样。原始音频仅经授权的数据通道，不进入认知事件。
3. 下行最多 3 帧在途。端点发送对应帧后返回带原序号的 `consumed`。只提交连续确认前缀，重复或已清空的回执不推进水位。末帧补零不计消费。MOSS 停止当前回复时发 `flush`，清空该回复未确认部分与滤波历史。上行序号缺口、接收器落后、最早在途帧 2 秒未确认或授权失效均终止动作。
4. 收到 `closed` 时立即停止双向媒体并关闭模型会话，无需补发静音。正常关闭最多等 5 秒取最终用量。结果 `evidence` 分为 `simulated`、`endpoint_acknowledged` 和无确认的 `none`。最后两种仅说明本次传输的回执状态，仍需独立验证对方听见和理解。

## 真实供应商与文件回放

在联网实例中显式启用 `gpt-live` 或 `moss-live`。测试包可通过 `Start.cmd --online` 启动。语音进程单独读取供应商凭据，宿主其他模型的凭据不会自动共享。以下为设置示意，路径只能由管理员配置，动作参数无权更换文件、网络地址或供应商。

```json
{
  "provider": "moss-live",
  "moss_voice": "暖暖",
  "input_pcm": "D:/audio/meeting.s16le",
  "credential_file": "D:/secrets/moss-key.txt",
  "tail_ms": 4000
}
```

- 凭据文件只含当前供应商的 API Key，最多 4096 字节。保存在实例、源码和发布目录之外，限制读取权限。请勿粘贴到配置、命令行或对话中。
- 输入须为无容器头的单声道、16 kHz、16 位有符号小端 PCM，非空且不超过 64 MiB。使用已有音频文件时可以先执行 `ffmpeg -i input.wav -ac 1 -ar 16000 -f s16le meeting.s16le`。仅提交有权发送给该供应商的音频与信息。
- `tail_ms` 控制结尾静音，真实服务默认 4000 ms，离线默认 100 ms，最大 15000 ms。它为模型留出回答时间。输入用尽且播放完毕后发起关闭，最多再等 5 秒接收最终回执。等待期间不再注入上下文。断线、硬撤销和授权过期立即停用后续效果，不自动重连或重放动作。
- 动作可带一个可选字符串参数 `instruction`。只有宿主签发的 `ContextView.intent` 进入指令通道。人格表达、定性心境、目标和披露后的记忆通过静默的 `thinking` 增量传入，获准表达的决策走 `commentary`。禁止把声学转写或供应商委派作为系统指令。服务端收到追加事件并不能证明模型已采用它，也无法收回已发送的信息。
- 插件用客户端委派模式。遇到后台需求时只提交不确定性观察，并向供应商说明当前没有已核实的执行结果。PCS 可以忽略它，也可以独立更新投影。插件不查询全局工作空间，不代替 PCS 自行签发行动。
- 真实服务可能计费。正常结案时 `provider_usage_ms` 仅采纳最终回执中的时长，缺失时为 `null`。上报单位为毫秒，属于外部自报，不作为可信代谢或账单。

| 模式 | 传输和播放语义 |
|---|---|
| `gpt-live` | [GPT-Live 1.1 主 WebSocket](https://developers.openai.com/api/docs/guides/voice-websockets)，双向 16 kHz Base64。没有逐块播完事件，消费进度依赖本地回放时钟或媒体端点回执，队列排空后才附估计字幕。参见[上下文与结案](https://developers.openai.com/api/docs/guides/live-conversations)及[客户端委派](https://developers.openai.com/api/docs/guides/live-delegation)。 |
| `moss-live` | [MOSS-Live 1.1](https://platform.moss.cn/docs/reference/moss-live)，上行 16 kHz PCM，下行 48 kHz PCM。使用会话级记忆，逐块绑定 `run_id`、`turn_id` 与 `chunk_id`，按[播放回执协议](https://platform.moss.cn/docs/scenarios/moss-live)处理打断和截断文本。 |

**交付边界** 动作结果区分生成、消费、丢弃和回执计数。水位按供应商原始下行采样率 `output_rate` 计算，上报连续、半开区间 `[start, end)`，字幕均带估计标志。回复缓存上限为 12 秒和 256 块，观察队列上限为 8 项。每 50 个播放节拍提交一次自然边界，结案补齐尚未上报的区间，续租由 SDK 独立处理。模拟消费和服务端回执均不能证明有人听见或目标达成。

## 源码构建和确定性复测

从 [Live Voice](https://github.com/Project-Persistent-Cognitive-System/pcs-plugin-live-voice) 克隆后，递归检出固定的公开 SDK。Cargo 工作区只含语音包。使用 Rust 1.96.0 和 Python 3.11+，首次联网执行 `cargo fetch --locked` 缓存依赖后可离线复测。

从个人 fork 克隆时，先在本仓执行 `git config --local submodule.pcs-sdk.url https://github.com/Project-Persistent-Cognitive-System/pcs-sdk.git`，避免相对地址指向个人账号下的同名仓库。

~~~powershell
git submodule update --init --recursive
cargo fetch --locked
cargo fmt --all --check
cargo test --offline --locked --workspace --all-targets
cargo clippy --offline --locked --workspace --all-targets -- -D warnings -D dead_code -D unused_imports
python -B tools/release.py --out target/dist
python -B tools/check_dist.py target/dist
~~~

打包需要新的输出目录。脚本核对插件版号、清单 API、IPC 和 SDK 固定提交，离线编译本机 release 版本，用 SDK 打包并重读。输出名包含版本和 Rust 目标平台。发版时为 `release.py` 增加 `--tag vX.Y.Z`，核对附注标签指向当前提交。已有制品不得覆盖。最后一步用 Cargo 依赖树独立复核声明，并验证四份文件的 SHA-256。

[Live Voice 工作流](.github/workflows/voice.yml) 从[公开 SDK 仓](https://github.com/Project-Persistent-Cognitive-System/pcs-sdk)匿名检出 gitlink 指向的提交，在 Linux、Windows 和 macOS 验证原生包。fork PR 与本仓 PR 都走只读门禁。新建版本标签并通过三平台检查后才会创建 GitHub Release 草稿。宿主兼容性还要验证下方联调用例。

下列联调命令在递归检出的 PCS 主仓库根目录执行。Windows 下 Cargo 可能把可执行文件创建成硬链接，打包前先复制到普通新文件。

```powershell
$voice = ".\plugins\live-voice"
cargo test --locked --manifest-path "$voice\Cargo.toml"
cargo clippy --locked --all-targets --manifest-path "$voice\Cargo.toml" -- -D warnings -D dead_code -D unused_imports
cargo build --release --locked --manifest-path "$voice\Cargo.toml"
$work = (New-Item -ItemType Directory -Path (Join-Path $env:TEMP "pcs-voice-$([guid]::NewGuid())")).FullName
Copy-Item -LiteralPath "$voice\target\release\live-voice.exe" -Destination "$work\voice.exe"
python -B .\dev\plugin-kit\pcs_plugin.py pack "$voice\manifest.json" "$work\voice.exe" "$work\voice.pcsp"
$env:PCS_VOICE_PACKAGE = "$work\voice.pcsp"
cargo test --manifest-path .\dev\Cargo.toml --locked -p pcs-app native_voice_replay -- --ignored
```

联调测试对受信的本机包直接签发测试波次，覆盖独立进程与模拟播放。若外部服务没有签发访问权限，可完整运行这套离线验证。真实模型的理解效果、对话自然度和长期人格一致性需要另行实验。

## 许可与再分发

本仓第一方代码采用 [Apache License 2.0](LICENSE)。供应商服务、凭据、语音素材及使用者提供的数据不随本许可授予。第三方组件保留各自的许可和版权声明。

每个平台的发行文件使用同一前缀 `live-voice-<版本>-<目标平台>`。安装器只读取 `.pcsp`。分发时请同时保留 `.LICENSE.txt`、`.THIRD-PARTY.txt`、Rust 标准库的 `.COPYRIGHT-library.html` 和四份文件各自的 `.sha256`。第三方清单按本次 Cargo release 实际编译或复用的依赖生成，含构建工具和过程宏，按来源标注并合并相同原文。清单保留 `ring` 的嵌套许可和 ISC 署名、`webpki-roots` 的 Mozilla 根证书数据条款及 Unicode 数据许可。

宿主集成包可运行 `python -B tools/release.py --notices-out target/notices`，按同一构建过程单独导出两份文本许可文件和摘要。集成方须另附所用工具链的 Rust 标准库声明，另行核对系统运行库及额外分发素材。
