DualVoice Rust — Windows amd64 便携版
====================================

一键部署：
  双击 install.cmd
  - 复制到 %LOCALAPPDATA%\Programs\VoiceAssistant
  - 创建桌面快捷方式 "Voice Assistant"
  - 自动启动 voice-assistant.exe

直接运行：
  双击 run.cmd 或 voice-assistant.exe

要求：
  - Windows 10/11 x64
  - Microsoft Visual C++ 2015-2022 x64 运行库
  - 可用麦克风；Steam / DualSense 功能按需使用

首次运行配置与日志位于：
  %LOCALAPPDATA%\VoiceAssistant

本包已包含全部所需离线模型（model/ 目录为真实文件，可整体复制到其他目录/机器）。
完整说明与源码：https://github.com/kovac121/dualvoice-rust
