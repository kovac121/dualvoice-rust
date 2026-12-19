# ADR-0001：ASR/VAD 采用 sherpa-onnx 单一底座

- **状态**：已接受
- **日期**：2026-10-13
- **关联**：设计哲学 3（最小依赖、无 torch）、2（完全离线）

## 背景

系统要求 ASR/VAD **纯 CPU、无 torch、完全离线、体积小**。候选：`sherpa-onnx`、`faster-whisper`、`vosk`、`whisper.cpp`、`FunASR/SenseVoice(torch)`。

## 决策

采用 **sherpa-onnx** 作为 ASR 与 VAD 的默认底座：

- 流式 ASR：`streaming-zipformer-zh-int8-2025-06-30`（`OnlineRecognizer`）。
- 非流式 ASR：`SenseVoiceSmall`（`OfflineRecognizer`）。
- VAD：内置 **Silero VAD**。
- 推理后端：`onnxruntime`（**不引入 torch**）。

## 理由

- **一个依赖满足三类需求**（流式 ASR + 非流式 ASR + VAD），契合"最小依赖"。
- 纯 onnxruntime，CPU 可跑，无 torch，契合"无 torch / 最小驻留"。
- 有现成中文模型，契合中文优先。
- 流式/非流式同源，天然支撑"双路伪流式"设计（见 design.md 4.3）。

## 后果

- 正面：依赖极少、离线、CPU 友好、双路 ASR 共用一套推理栈。
- 负面：中文不采用其 Whisper 支持（社区反馈中文 CER 偏高），锁定 zipformer/SenseVoice。
- 缓解：`ASRBackend` 适配器保留，`faster-whisper` / `vosk` 作为按需备选。
