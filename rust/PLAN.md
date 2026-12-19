# Voice Assistant — Rust 生产宿主重写实施计划（M0 → M6）

> 同步自 [`../docs/plan/rust-rewrite.md`](../docs/plan/rust-rewrite.md)，并补充了 Python→Rust 逐文件映射表，供 `rust/` 工作区直接执行。

---

## 1. 量化目标（对比当前 Python 基线）

| 指标 | Python 基线（2026-12-18） | Rust 生产目标 |
|---|---|---|
| 托盘图标出现 | ~200 ms | **< 100 ms** |
| 冷启动到可说话 | ~1.93 s | **< 0.6 s** |
| 常驻专用工作集（托盘 + 灵动岛 + 模型就绪） | 305.1 MB（主 29.4 + Worker 275.1） | **~90–140 MB**（主要为 ONNX 权重与 ORT Arena） |
| TTS 打断（Barge-in）停止延迟 | ~30–60 ms | **< 20 ms** |
| 分发形态 | Python 3.12 `.venv` | **免安装单目录绿色包**（`voice-assistant.exe` + `sherpa-onnx-c-api.dll` + `onnxruntime.dll` + `plugins/` + `model/`） |

---

## 2. 线程并发架构

```text
┌─────────────────── 单进程 voice-assistant.exe ────────────────────┐
│ [UI 主线程]       Win32 消息循环：托盘、原生 Direct2D 灵动岛、       │
│                   按需懒创建/关闭销毁 Slint 4 页主窗口               │
│       ▲  (有界 crossbeam/flume channel + PostMessageW)             │
│ [Audio RT 线程]   cpal WASAPI 采集 → 预分配环形缓冲（零堆分配/无锁）  │
│ [HID 线程]        DualSense 只读监听 / BT 麦 530Hz 读 + 93.75Hz 发 │
│ [ASR/KWS 线程]    sherpa-onnx C-API：KWS + Silero VAD + Zipformer  │
│ [Exec/TTS 线程]   全局串行执行锁、超时/取消、后台索引刷新、           │
│                   SAPI/神经 TTS 合成与 Barge-in 播放               │
└───────────────────────────────────────────────────────────────────┘
```

---

## 3. Cargo Workspace 结构与 Python 源码对照表

```text
rust/
├── Cargo.toml                  # Workspace 根配置
├── AGENTS.md                   # Agent 入口手册
├── PLAN.md                     # 本计划
├── vendor/sherpa-onnx/         # 预编译 C-API（git 忽略，已从 ../.venv 同步）
└── crates/
    ├── va-core/                # 纯逻辑（零 OS/模型依赖，100% 跨平台单测）
    ├── va-os-win/              # windows crate 实现 SystemController 与 SAPI TTS
    ├── va-audio-asr/           # cpal 音频 + sherpa-onnx C-API FFI + Barge-in 播放
    ├── va-gamepad/             # DualSense 只读 HID + Untethered 避让 + BT Opus/ViGEmBus 桥接
    ├── va-plugin-steam/        # 内置 Steam L2 适配器
    ├── va-cli/                 # 无 GUI CLI（文本/WAV 回放、插件校验、黄金集对拍、延迟基准）
    └── va-app/                 # 桌面宿主（Win32 托盘 + Direct2D 灵动岛 + Slint 4 页控制台）
```

### Python → Rust 模块对照映射

| Rust Crate / 模块 | 对应 Python 参考源码（位于 `../`） | 核心职责 |
|---|---|---|
| `va-core::contracts` | `core/contracts.py`, `core/context.py`, `core/os_api.py` | `ASRResult`, `Decision`, `AppEntry`, `WindowInfo`, `ContextSnapshot`, `SystemController` / `AsrBackend` / `TtsBackend` traits |
| `va-core::normalize` | `core/normalize.py` | NFKC、全半角、繁简转换、口语语气词/犹豫词与句尾助词清洗、中文数字解析 |
| `va-core::pinyin` | `core/pinyin_lite.py` | `build.rs` 编译期生成常用汉字拼音静态表 + 多音词表 |
| `va-core::app_names` | `core/app_names.py`, `core/retrieve.py`, `core/name_learning.py` | 本机应用词表构建、模糊/拼音检索、个人别名同音直通、候选歧义（≤4 项） |
| `va-core::plugins` | `core/plugins/{contracts,schema,loader,router,executor}.py`, `core/plugin_cli.py` | `plugin.yaml` / `intents.yaml` 校验、铁律 2 禁词检查、`hassil` 子集句式编译器、冲突检测、窗口感知路由 |
| `va-core::session` | `core/session.py`, `core/assembly.py`, `core/router.py` | 会话编号隔离、取消令牌、候选确认（120s TTL）、高危二次确认（15s TTL + `context_token` 绑定）、语音记住别名 |
| `va-core::executor` | `core/executor.py`, `core/index.py` | 串行执行锁、超时保护、索引合并（`base` + `user_overrides`）、策略降级、三态验证映射 |
| `va-core::profile` | `core/local_profile.py` | install-relative 路径解析与 `%LOCALAPPDATA%\VoiceAssistant` 个人数据/缓存分离读写 |
| `va-core::audit` | `core/audit.py`, `core/trace.py`, `core/diagnostics.py` | `trace.jsonl` / `pipeline.jsonl` 实时追加、保留策略清理、显式诊断 WAV 保存 |
| `va-os-win::discovery` | `core/discovery.py` | 开始菜单/桌面 `.lnk` 只读 COM 解析、UWP `AppsFolder`、默认浏览器 `HTTPS UserChoice`、缓存优先 + 后台刷新 |
| `va-os-win::window` & `input` | `core/windows.py` | 无参单实例窗口恢复、`QueryFullProcessImageNameW`、前台窗口探测、`SendInput` 硬件扫描码、优雅 `WM_CLOSE`、音量/媒体键 |
| `va-os-win::sapi_tts` | `core/tts.py`, `core/backends/offline.py` (SAPI) | COM `ISpVoice` 渲染内存 PCM16 WAV + 固定话术预渲染缓存 |
| `va-audio-asr::input` | `core/audio.py`, `core/input_devices.py` | `cpal` WASAPI 采集、系统默认输入动态跟随/指定设备、预分配环形缓冲、近静音 RMS 门控 |
| `va-audio-asr::sherpa_ffi` | `core/backends/offline.py`, `core/wake_vad.py` | 薄 FFI 绑定 `vendor/sherpa-onnx`：`StreamingZipformer`(+`bpe.vocab` 校验与含数字 OOV 过滤动态热词)、`Paraformer`、`KeywordSpotter`、`Silero VAD`、`OfflineTts` |
| `va-audio-asr::playback` | `main.py` (TTS playback & barge-in) | WAV 异步播放与 < 20ms 瞬时 Barge-in 打断 |
| `va-gamepad::protocol` & `hid_readonly` | `core/gamepad_ptt.py` | DualSense / DS5 Edge `0x01`/`0x31` 报文解析、音频帧过滤、共享只读 HID、`DS5 Untethered` 自动避让、PTT & D-Pad 灵动岛导航 |
| `va-gamepad::bt_bridge` | `core/ds5_bt_audio.py` | `0x36` TX (93.75Hz) + `0x31` RX (530Hz) + `libopus` 动态加载解码 + 48k→16k 抗混叠降采样 + Win32 `DeviceIoControl` ViGEmBus 虚拟 DS4 |
| `va-plugin-steam` | `core/steam_local.py`, `plugins/steam/adapter.py` | 纯 Rust VDF/ACF 解析、Steam 注册表探测、大屏/游戏中状态、自动拉起 Steam 与游戏、安全关闭游戏 |
| `va-app::tray` & `island` | `gui/tray.py`, `gui/island.py` | 原生 Win32 托盘 + Direct2D 真圆角胶囊灵动岛（不抢焦点、波形条、实时转写、候选/确认卡片、手柄导航） |
| `va-app::dashboard` | `gui/desktop.py`, `gui/data.py`, `gui/theme.py` | **Slint** 4 页 Material Design 3 控制台（按需懒加载、关闭即销毁） |

---

## 4. 分阶段实施里程碑与可失败验收标准

### M0：工具链验证 + 黄金对拍夹具 + Workspace 骨架（1–2 天）
- [x] 验证 `rustc` / `cargo` + MSVC `link.exe` 端到端编译运行通过（Hello binary）。
- [x] 确认 `vendor/sherpa-onnx/` 含 `c-api.h`、`sherpa-onnx-c-api.{dll,lib}`、`onnxruntime.dll`。
- [x] 用 `../.venv/Scripts/python.exe` 运行一次性导出脚本，从现有 Python 实现与单测生成黄金对拍 JSON 到 `../corpus/rust_parity/`：
  - `normalize.json`（口语语气词、助词、繁简、数字）
  - `pinyin_app_names.json`（拼音检索、同音别名直通、候选排序）
  - `plugins_routing.json`（`core_system` + `steam` 全量 `tests.yaml` + 上下文标签/冲突用例）
  - `gamepad_frames.json`（DualSense USB `0x01` / BT `0x31` / 音频帧 / 组合键 / 防抖用例）
- [x] 初始化 `Cargo.toml` 与 7 个 crate 空壳。
- **验收**：`cargo test --workspace` 与 `cargo clippy --workspace` 零错误零警告。

### M1：`va-core` 纯逻辑与声明式插件引擎（3–5 天）
- [x] 实现 `contracts`, `normalize`, `pinyin`（`build.rs` 静态表）, `app_names`, `profile`, `session`, `executor`, `audit`。
- [x] 实现 YAML 插件加载器、Schema 与铁律 2 禁词检查、`hassil` 兼容句式编译器（`<rule>`、`[opt]`、`(a|b)`、`{slot}`、`lists`、`ignore_whitespace`、`check_conflicts`）。
- [x] 编写内存 Fake 端口替身与全链路状态机测试（高危 15s 二次确认 + 切窗失效、120s 候选单次令牌、语音记住别名）。
- **验收**：`va-core` 零外部依赖通过全部 M0 黄金夹具，与 Python 输出 **100% 一致**。

### M2：`va-os-win` + `va-plugin-steam` + `va-cli` 执行闭环（3–4 天）
- [x] 用 `windows` crate 实现 `.lnk` COM 解析、UWP 枚举、默认浏览器读取、缓存优先 + 后台刷新。
- [x] 实现无参单实例窗口恢复、前台窗口探测、`SendInput` 硬件扫描码、`WM_CLOSE`、音量/媒体键、三态 `verify`、COM `ISpVoice` SAPI TTS。
- [x] 实现 `va-plugin-steam`（纯 Rust VDF/ACF 解析、游戏/大屏状态、安全关闭与截图）。
- [x] 实现 `va-cli` 文本执行与插件校验子命令（替代 `core/plugin_cli.py`）。
- **验收**：真机用 `va-cli` 文本执行「打开微信」「音量调大两格」「玩黑神话」等指令，扫描/匹配/执行/三态核验/SAPI 回执/JSONL 审计全通。

### M3：`va-audio-asr` 语音全链路（4–6 天）
- [x] 用 `cpal` 实现 WASAPI 音频采集与动态跟随系统默认输入、预分配环形缓冲。
- [x] 实现 `sherpa-onnx-c-api` 薄 FFI：`StreamingZipformer`（含 `bpe.vocab` 校验与含数字 OOV 过滤动态热词）、`Paraformer`、`KeywordSpotter`（`kws-zh-en-3m`）、`Silero VAD`、`OfflineTts` 接缝。
- [x] 实现 WAV 播放与 < 20ms Barge-in 随时打断。
- **验收**：`va-cli --voice` 在实体机跑通「说话 → 流式出字 → 执行 → 回执 → 随时打断」；实测 Barge-in 停止 ~1.4 ms（< 20 ms），宿主自身开销 ~24 ms 到托盘（173.5 MB Zipformer INT8 ONNX 权重占主要内存与 ~1.25s ORT 加载耗时）。

### M4：托盘常驻 + 原生 Direct2D 灵动岛 + DualSense 只读手柄（5–7 天）
> **日常可用里程碑**：完成后大屏/无键鼠场景即可日常替代 Python 版。
- [x] Win32 原生系统托盘（实测 ~24 ms 出现 < 100ms、状态切换、右键菜单）。
- [x] Win32 + Direct2D 真圆角灵动岛（`WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW`、能量条动画、实时转写、候选与二次确认卡片、`WM_MOUSEACTIVATE -> MA_NOACTIVATE` 永不抢焦点）。
- [x] `va-gamepad` 模式 A：共享只读 DualSense / DS5 Edge 监听、`DS5 Untethered` 自动避让、PTT 状态机 + D-Pad 导航灵动岛与记住别名（100% 通过 `gamepad_frames.json` 对拍）。
- **验收**：全屏/无边框游戏下按手柄键唤出灵动岛说话不切窗、手柄方向键可选单/记住别名；单进程托盘待机零 Python/Tk/Slint 进程开销。

### M5：Slint 懒加载 4 页控制台主窗口（4–6 天）
- [x] 用 **Slint** 实现 4 页 Material Design 3 桌面窗口：
  1. **控制台**：状态总览、手动开始/停止、实时转写、候选确认/记住、延迟拆解。
  2. **应用与别名**：本机应用搜索、个人别名增删、手动重扫索引。
  3. **请求历史**：有界读取 `pipeline.jsonl`（2 MB / 100 条）、详情与导出。
  4. **设置与诊断**：输入路由（跟随默认/指定）、TTS 音色/开关、手柄模式与按键绑定、诊断录音开关与回放。
- [x] 托盘隐身启动时不创建 Slint 窗口（`LazyDashboardHost` 零初始化）；关闭主窗口时彻底销毁 `DashboardWindow` 释放 UI 内存。
- **验收**：功能完整覆盖 Python 桌面端；关闭主窗口后内存回落至托盘待机基线。

### M6：DS5 蓝牙麦桥接整合 + 哲学守护测试 + 绿色打包（4–6 天）
- [x] 实现 `va-gamepad` 模式 B（整合替代 `DS5 Untethered`）：`0x36` 93.75Hz TX + `0x31` 530Hz RX + 动态加载 `libopus` 48k→16k 解码 + Win32 `DeviceIoControl` ViGEmBus 虚拟 DS4，与模式 A 共享同一套 PTT/导航状态机。
- [x] 将 `../docs/design.md §0.4` 哲学机械检查集成进 `cargo test`（`crates/va-cli/tests/philosophy_guards.rs`）：
  - 零 `model ==` 分支、零 `cmd/path/url/id` 契约字段、零 shell 启动、检查 `Cargo.lock` 零外网 HTTP 客户端、用户配置永不覆写、未知应用安全降级。
- [x] 构建单目录免安装绿色包（`rust/dist/voice-assistant-portable/` + `rust/scripts/package_portable.ps1`），待实体机长稳/UIPI 实操验收后与用户确认是否归档旧 Python 代码。

### M7：DS5 无感流式交互与产品体验升级（Post-Migration，M6 迁移闭环完成后实施）
> **原则**：M0–M6 严格以与 Python 行为对拍、跑通 Rust 生产宿主为先；全部迁移落地后再统一在 M7 做体验演进，避免中途边迁边改需求。

#### 7.1 触发入口与零冲突边界
- [x] **长按触控板优先 + 多态零冲突入口**：默认倾向**长按触控板**触发语音；共享只读模式下支持可选**电容双指轻搭**（不触发物理 Click，99% 游戏无感）；在模式 B（BT 麦 + ViGEmBus 桥接）中增加触控板 ~220ms Tap-Hold 延迟分流（短按补发透传游戏，长按拦截进语音）。
- [x] **标准外部映射热键（含 `F24`）与“零第三方特判”策略**：提供标准全局 PTT 热键入口（支持 `F24`），让使用 DSX / DS4Windows / Steam Input / reWASD 的玩家直接在各自工具里映射吞键；**绝不为闭源第三方 DS5 软件编写专属适配代码**，默认严格共享只读不发输出包。
- [x] **游戏态零抢键策略**：前台为游戏或 Steam 大屏时，默认禁用裸 `方向键 / × / ○ / □` 灵动岛导航（高危确认严禁裸 `×` 触发），所有极少数歧义与高危确认统一走语音闭环或静默超时收起，杜绝打断游戏操作。

#### 7.2 流式无感交互与感官反馈
- [ ] **录音自动闪避压音（Audio Ducking）**：开始录音瞬间经 WASAPI 平滑压低背景/游戏音量（约 20%–30%），松手提交瞬间恢复——兼顾外放/震动抗噪与全屏盲操感知。
- [ ] **极简提示音（Earcons）替代默认啰嗦 TTS**：默认采用 60–100ms 清脆短音效反馈开始/成功/取消；**对 `Unverified`、近静音与低置信度杂音彻底静默**（仅写入 `trace.jsonl`，绝不播报“操作结果未确认 / 没听清”）；TTS 仅保留给需播报新信息的场景或用户显式开启的语音模式。
- [ ] **流式意图实时预览与预解析（零尾延迟）**：按住说话期间对 Streaming Zipformer 的稳定 partial 跑轻量 `va-core` 路由预览，在灵动岛提前亮出锁定目标芯片（如 `▶ 黑神话：悟空`），松手瞬间 0ms 延迟触发；识别偏离时松手前即可一眼发现并纠偏。
- [ ] **执行后 3–5 秒微调/反悔窗口（Follow-up Context）**：在 `va-core::session` 增加短时粘滞上下文（如刚调完音量/刚选错候选），支持顺嘴补一句 *“再大点 / 小点 / 静音 / 算了 / 第二个”* 而无需重说完整指令。
- [ ] **客厅 3 米可读动作回执与 30 秒冷启动引导**：Direct2D 灵动岛按大屏/电视可视距离优化大号动作芯片 + 目标名 + 原文对照，识别落空可顺手 *“记住叫 XX”*；首次启动提供 3 行极简引导卡（手柄✓ + 麦实时电平 + 首条体验指令）。

#### 7.3 离线世界知识与高频游戏伴随动作
- [x] **构建期 LLM 蒸馏 Steam 离线外号表**：开发/发版期离线生成 Steam 热门 Top 3000–5000 款游戏的 `app_id → 中文外号/简称` 静态表（< 200 KB，0 联网、0 延迟，永不覆写 `user_overrides`），扫描本机 Steam 库时按 `app_id` 精确捞出外号注入 Zipformer 动态热词（如“老头环 / 黑猴 / 小丑牌 / 猛汉王”开箱即中）。
- [x] **高频游戏伴随刚需动作**：补齐 WASAPI **单进程独立音量**（*“游戏声音小一点 / 音乐大一点”*）、切出浏览器/聊天与一键 *“回游戏”*、媒体切歌/暂停、截图与定时提醒/关机；并在 `va-core::router` 前支持确定性 2-clause 复合口令（`然后 / 顺便 / 并 / 再`，上限 2 步，遇高危或歧义即停）。

#### 7.4 远期按需：网关灯效与 Untethered 轻量 IPC 钩子
- [ ] **DS5 灯条状态反馈（仅网关可控写通道）**：在自管输出报文的模式 B（或未来 Untethered 钩子）中，以触控板灯条颜色提示录音/确认/失败状态，结束后精确还原游戏原色（严禁在共享只读模式下抢写 HID Output）。
- [ ] **可选 `DS5 Untethered` 轻量 IPC 协同钩子（松耦合，绝不代码级 Fork 合并）**：仅在自用无线场景确有刚需时，给 `Kopru.Core` 维护一个百行级 Named Pipe 钩子（优先尝试上游 PR），向 `va-gamepad` 提供 220ms 触控板真吞键与灯条联动，保留 Untethered 原生自适应扳机/音频触觉与零 GPL 传染边界；未检测到钩子时自动无缝降级至零驱动只读后端。
