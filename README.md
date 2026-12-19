# DualVoice Rust — DualSense 离线无线语音副驾

面向 Windows 玩家的 **DualSense（DS5 / Edge）离线无线语音副驾**：纯 CPU、零显存、零 LLM、完全离线。  
以 **DualSense 触控板长按 / 电容双指轻搭 / F24 全局热键 / 离线唤醒词** 为入口，完成：

`语音采集 → 流式 ASR → 口语归一化 → 确定性规则/拼音别名检索 → 安全执行 → 语音与灵动岛回执`

## 特性

- **完全离线**：无云端、无本地 LLM、无网络客户端依赖；Cargo.lock 内置离线守护测试
- **Rust 原生单进程多线程宿主**：Win32 托盘 + Direct2D 灵动岛（不抢游戏焦点）+ 按需 Slint 控制台
- **离线语音链路**：sherpa-onnx 流式 Zipformer（中英双语）、Silero VAD、离线 KWS 唤醒词
- **DualSense 集成**：共享只读 HID、DS5 Untethered 自动避让、模式 B BT 麦 Opus 桥接与 ViGEmBus 虚拟 DS4
- **Steam 与游戏伴随**：启动/截图/回游戏/二次确认关闭游戏、包装器快捷方式进程树窗口解析、Steam 离线外号热词
- **安全与可验证**：确定性路由、参数数组启动（零 shell）、高危操作二次确认、三态验证与后台异步复核
- **可移植**：单目录便携包，不依赖 Python

## 下载与一键部署（Windows amd64）

前往 [Releases](https://github.com/kovac121/dualvoice-rust/releases/latest) 下载：

- `voice-assistant-amd64-windows-portable.zip`（已包含全部运行模型）
- 校验文件 `.sha256`

解压后双击 **`install.cmd`**：会部署到 `%LOCALAPPDATA%\Programs\VoiceAssistant`、创建桌面快捷方式并启动。  
也可以直接双击 **`run.cmd`** 便携运行。

系统要求：
- Windows 10 / 11 x64
- Microsoft Visual C++ 2015–2022 x64 运行库（`onnxruntime.dll` 依赖）
- 可用麦克风；Steam / DualSense 功能按需使用

首次运行会在 `%LOCALAPPDATA%\VoiceAssistant\` 下生成本机配置、索引与日志，不会写入用户私有别名。

## 仓库结构

```text
.
├── rust/                  # Cargo workspace（7 个 crate）
│   ├── crates/va-core/    # 纯逻辑、插件引擎、会话/执行器与安全契约
│   ├── crates/va-os-win/  # Windows SystemController / 窗口 / 音频会话 / SAPI TTS
│   ├── crates/va-audio-asr/ # WASAPI、sherpa-onnx FFI、Barge-in 播放
│   ├── crates/va-gamepad/ # DualSense HID / KWS / BT 麦桥接
│   ├── crates/va-plugin-steam/ # Steam 离线插件与窗口感知动作
│   ├── crates/va-cli/     # CLI / 插件校验 / 黄金对拍 / 哲学守护测试
│   ├── crates/va-app/     # 桌面宿主：托盘 + Direct2D 灵动岛 + Slint 控制台
│   ├── scripts/           # 便携打包脚本等
│   └── vendor/sherpa-onnx/ # 预编译 C-API DLL/lib 与头文件（便于离线编译）
├── plugins/               # 声明式插件 YAML 与 schema
├── configs/execute.json   # 默认运行时配置
├── corpus/rust_parity/    # 与参考原型对拍的黄金夹具
└── docs/                  # 设计哲学与架构决策记录
```

## 从源码构建

需要 Rust stable（MSVC 工具链，本仓库在 `rustc 1.100` 测试）与 Windows SDK / MSVC Build Tools。

```powershell
cd rust
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --offline -- -D warnings
cargo test --workspace --offline
cargo build --release --workspace --offline
```

模型权重不提交到 Git。使用 Release 包可直接运行；若从源码打包，请先把以下三个模型目录放入仓库根目录的 `model/`：

- `model/streaming-zipformer-bilingual-zh-en`
- `model/kws-zh-en-3m`
- `model/vad`

然后执行：

```powershell
.\rust\scripts\package_portable.ps1 -CopyModels
```

产物位于 `rust\dist\voice-assistant-portable\`。

## 隐私与安全

- 不发起任何外网/局域网连接；无 HTTP 客户端依赖
- 所有进程启动均使用参数数组，禁止 shell 拼接
- 高危操作（删除/卸载/关机/重启/关闭游戏等）需语音二次确认
- 窗口解析与进程树校验避免误关非游戏窗口

## 许可证

本项目代码采用 [MIT License](LICENSE)。  
第三方组件与模型来源见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
