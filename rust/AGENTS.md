# AGENTS.md — Voice Assistant Rust 生产宿主重写入口

> **给新工作区 Agent 的操作手册。** 打开 `f:\voice-assistant\rust\` 作为独立工作区时，先读本文件与 [`PLAN.md`](PLAN.md)。
> 父目录 `..`（`f:\voice-assistant\`）保存着完整的 Python 逻辑原型、模型权重、插件 YAML、设计文档与测试资产，可随时只读参考与行为对拍。

---

## 1. 项目一句话

将父仓库重写为面向 Windows 玩家的 **DualSense（DS5 / Edge）离线无线语音副驾**（**单进程多线程 Rust 原生宿主**，纯 CPU、0 显存、0 LLM、完全离线），聚焦 Steam 大屏与游戏伴随场景：以**长按触控板**为核心语音入口、流式语音无感一步直达、不抢游戏焦点且**游戏态绝不抢占游戏键**，目标冷启动 < 0.6s、常驻专用内存 ~90–140 MB（Python 基线为 1.93s / 305.1 MB）。

---

## 2. 已锁定的架构与选型（不得擅自推翻）

| 维度 | 锁定方案 |
|---|---|
| **仓库定位** | 父仓库 `f:\voice-assistant\` 下的 `rust/` Cargo Workspace；共享父目录 `../model/`、`../plugins/`、`../configs/execute.json`、`../corpus/` |
| **进程/并发模型** | **单进程多线程 + 有界 Channel**（UI 主线程 / Audio RT 线程 / HID 线程 / ASR+KWS 线程 / Exec+TTS 线程），彻底取代 Python 多进程 IPC |
| **常驻界面（托盘 + 灵动岛）** | **原生 Win32 + Direct2D**（`WS_EX_LAYERED \| WS_EX_NOACTIVATE \| WS_EX_TOPMOST` + `UpdateLayeredWindow`），常驻仅 ~2–5 MB，100% 不抢游戏焦点 |
| **主设置/控制台窗口（4 页）** | **Slint**（Material Design 3 质感、按需懒创建、关闭窗口即销毁释放内存） |
| **ASR / KWS / VAD / TTS 底座** | 预编译 Windows x64 **`sherpa-onnx-c-api.dll` + `onnxruntime.dll`** 薄 FFI（已就绪于 `vendor/sherpa-onnx/`，严禁从源码编译 C++/CMake） |
| **声明式插件与 L2** | `va-core` 内置 `hassil` 子集句式编译器（100% 兼容 `../plugins/*/intents.yaml`）；Steam L2 编译为内置 Rust crate（`va-plugin-steam`），**不内嵌 Python 解释器** |
| **DualSense 手柄体系** | `va-gamepad` 优先以**长按触控板**触发语音，支持双模式：① 默认共享只读 HID + `DS5 Untethered` 自动避让（M4）；② 可选/整合模式：内置 BT 蓝牙麦 Opus 解码（48k→16k）+ Win32 `DeviceIoControl` ViGEmBus 虚拟 DS4 桥接（M6，后续支持触控板短按透传/长按拦截）。**游戏态默认不监听裸 `方向键/×/○/□` 导航，避免与游戏操作冲突** |

---

## 3. 五条铁律（继承自 `../docs/design.md §0`，违反即 bug）

1. **模型是耗材，接口才是资产**：主循环不出现 `if model == "xxx"`，全部走 trait 适配器（`AsrBackend` / `TtsBackend` / `SystemController` / `PluginAdapter`）。
2. **完全离线**：禁止任何外网/局域网连接，`Cargo.lock` 禁止引入 HTTP/网络客户端依赖。
3. **语义与执行彻底分离**：`Decision` / 插件槽位 schema **不得**出现 `cmd` / `path` / `url` / `id` 字段；执行器自己从受信索引解析目标。
4. **一切输入不可信**：进程启动一律参数数组（`Command::new(exe).args(...)`），**严禁**任何 shell 拼接执行（`cmd /c`、`powershell -Command` 等）。
5. **用户配置永不被覆盖**：`%LOCALAPPDATA%\VoiceAssistant` 下的个人别名与用户覆盖配置永不被扫描器自动改写；`base` 缓存与个人配置分离。

---

## 4. 本机环境与关键路径

| 项 | 路径 / 值 |
|---|---|
| **Rust 工具链** | `rustc 1.100.1` / `cargo 1.100.1`（`stable-x86_64-pc-windows-msvc`） |
| **Cargo / Rustup 目录** | `CARGO_HOME=F:\rust\cargo`，`RUSTUP_HOME=F:\rust\rustup`（已写入用户环境变量，不占 C 盘） |
| **MSVC Build Tools** | `F:\VSBuildTools`（桌面 C++ 链接器与 Windows SDK） |
| **本地下载代理** | 若拉取 crates.io 需要代理，可用 `HTTP_PROXY=http://127.0.0.1:7890` / `HTTPS_PROXY=http://127.0.0.1:7890`（勿硬编码写死进持久配置，以免关代理后失效） |
| **预编译 sherpa-onnx C-API** | `vendor/sherpa-onnx/`（同步自 `../.venv/Lib/site-packages/sherpa_onnx/`，含 `include/sherpa-onnx/c-api/c-api.h` 与 `lib/sherpa-onnx-c-api.{dll,lib}`、`lib/onnxruntime.dll`） |
| **共享模型与配置** | `../model/`（`streaming-zipformer-bilingual-zh-en`、`kws-zh-en-3m`、`vad/silero_vad.onnx`、`paraformer-zh-small`）、`../plugins/`、`../configs/execute.json` |
| **Python 参考原型与测试** | `../core/`、`../gui/`、`../plugins/steam/adapter.py`、`../main.py`、`../tests/`（Python 解释器：`../.venv/Scripts/python.exe`） |

---

## 5. Python 原型已踩过的硬坑（迁移时务必保留修复，别重踩）

1. **StreamingZipformer 动态热词 OOV 坑**（参考 `../core/backends/offline.py`）：含数字或未在 `bpe.vocab` 中的热词会导致 `sherpa-onnx` 跳过整份热词并刷屏报错；必须先按 `bpe.vocab` 逐词校验并过滤 OOV，再传入 `hotwords_buf` / `hotwords_file`。
2. **拼音内存膨胀坑**（参考 `../core/pinyin_lite.py`）：仅构建 `U+4E00..U+9FFF` 常用汉字紧凑查表 + 高频应用多音词表，在 Rust 中通过 `build.rs` 生成静态表，零启动堆分配。
3. **单实例应用窗口恢复坑**（参考 `../core/windows.py`）：无额外参数的启动请求先用 `QueryFullProcessImageNameW` 匹配完整可执行路径尝试恢复唯一现有可见/隐藏主窗口（无 owner、非工具窗、标题匹配 exe stem），避免单实例软件重复拉起只转发到后台；`verify` 严格三态（`Verified / Failed / Unverified`），绝不把创建进程或派发按键冒充为已核实。
4. **DualSense 共存与协议坑**（参考 `../core/gamepad_ptt.py`、`../core/ds5_bt_audio.py`）：
   - 只读模式必须使用 `GENERIC_READ` + `FILE_SHARE_READ | FILE_SHARE_WRITE`，绝不发任何输出报告；必须过滤音频/麦标记的 `0x31` 帧（`byte[1] & 0x02 != 0`）；检测到 `DS5 Untethered` 运行时自动把 `mute` 避让到 `touchpad`。
   - BT 麦桥接模式：`0x36` TX 93.75 Hz（采集时 `mask=0x7F`，空闲 `0x7E`），`0x31` RX 530 Hz，剔除 `byte[3]==0xD4` 71B Opus 音频帧后再经 `DeviceIoControl` 转发 ViGEmBus 虚拟 DS4，Opus 48kHz 单声道 3:1 抗混叠降采样到 16kHz PCM16。
5. **灵动岛不抢焦点坑**（参考 `../gui/island.py`）：窗口必须设置 `WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW`，显示用 `SW_SHOWNOACTIVATE`，处理 `WM_MOUSEACTIVATE` 返回 `MA_NOACTIVATE`，保证全屏/无边框游戏绝不切窗。
6. **系统默认麦克风跟随坑**（参考 `../core/input_devices.py`）：默认模式「跟随系统默认输入」每次开始录音时动态解析系统默认设备，不把启动时枚举的物理设备固化到用户配置；正在录音时不被设置变化抢切。
7. **TTS 随时打断（Barge-in）**：新触发录音、手柄按键按下或唤醒词触发瞬间立即中止当前 TTS 播放（目标 < 20ms），且避免回执语音被麦克风回采。
8. **游戏态零抢键与无感流式语音原则**：在游戏或 Steam 大屏前台时，灵动岛绝不监听裸 `方向键 / × / ○ / □`（防止共享只读下双发打断游戏或误确认高危操作）；交互上优先通过流式 partial 实时意图预览、动态热词与个人别名直通做到一句话一步直达，极少数歧义/高危确认统一走语音闭环或静默超时退出。
9. **Non-Steam 快捷方式包装器窗口解析坑**（参考 `../plugins/steam/adapter.py`）：快捷方式 exe 可能只是控制台适配器/启动器（如 `OoT-DS5-Adapter.exe`），真正游戏窗口属于其子进程（`hookshot.exe`）；关闭/截图/回游戏必须按进程树查找真实游戏窗口并优先非控制台窗口，绝不能只按快捷方式 exe 精确匹配而误关包装器控制台。

---

## 6. 当前进度（★ 每次里程碑后更新）

| 项 | 状态 |
|---|---|
| **当前里程碑** | **M0 → M6 全部完成，M7.1 + M7.3 已交付**：全部 7 个 Rust crate 通过 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets --offline -- -D warnings`、`cargo test --workspace --offline` 全绿（含黄金对拍、Steam `tests.yaml`、M6 哲学机械守护与 M7.1/M7.3 测试）。M7.1：默认长按触控板、电容双指轻搭、模式 B 触控板 220ms Tap-Hold 短按透传/长按拦截、`F24` 标准全局 PTT 热键、游戏/大屏前台零抢键（裸导航与裸 `×` 高危确认禁用、静默超时收起）；M7.3：3200 条 <200KB Steam 离线外号静态表按 AppID 注入热词、WASAPI 单进程独立音量、切出浏览器/聊天、一键回游戏、提醒/定时关机（高危二次确认）、2-clause 复合口令（然后/顺便/并/再，上限 2 步）。已完成 Thin LTO Release 构建与便携绿色包 `rust/dist/voice-assistant-portable/`。 |
| **下一步行动** | 关闭正在运行的旧 `voice-assistant.exe` 实例后重跑全仓测试，并执行 `scripts/package_portable.ps1 -OutDir <非沙箱目录>`（避免继承 `F:\voice-assistant` 的 `Low Mandatory Level` 标签导致子进程 Steam 提示注册表不可写）；继续实体机游戏伴随/DualSense 真机实操与 UIPI 验收（重点复测《时之笛》等 Non-Steam 包装器快捷方式的“关闭游戏”）；按需推进 **M7.2**（Audio Ducking、极简提示音、流式意图预览、3–5 秒微调窗口、大屏回执与首次引导）与 M7.4 远期项，并与用户确认是否归档旧 Python 原型。 |
| **最近修复** | 2026-12-19：① 修复 Non-Steam 包装器快捷方式“关闭游戏”误关适配器控制台导致真正游戏仍在运行、后续反复确认却报“未找到运行中的游戏窗口”的问题；新增 `SystemController::find_game_window_for_path` 进程树窗口解析并优先真实子进程游戏窗口。② 补强进程内启动验证：`launch_app` 600ms 快速判定 + 后台 4s 异步复核（Steam `RunningAppID`/进程树窗口），新增 `SystemController::unverified_receipt` / `take_verification_updates`，异步启动先回执“正在打开 XX”，确认后由运行时回填状态与灵动岛为已确认。 |

---

## 7. 工作约定

- 严格按 [`PLAN.md`](PLAN.md) 的 **M0 → M6** 逐阶段推进，每阶段必须满足可失败验收标准再进入下一阶段。
- 涉及现有行为细节拿不准时，直接读取 `../core/`、`../gui/`、`../tests/` 中对应的 Python 实现与单测对拍，**以 Python 已验证行为 + `../docs/design.md` 为准**。
- 不要自动执行 `git commit`，除非用户明确要求。
