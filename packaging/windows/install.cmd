@echo off
setlocal EnableExtensions
chcp 65001 >nul

set "SRC=%~dp0"
set "DEST=%LOCALAPPDATA%\Programs\VoiceAssistant"

echo.
echo 正在部署 DualVoice Rust（语音助手）到:
echo   %DEST%
echo.

if not exist "%DEST%" mkdir "%DEST%" >nul 2>nul

robocopy "%SRC%." "%DEST%" /E /NFL /NDL /NJH /NJS /NP >nul
if errorlevel 8 (
    echo 部署失败：复制文件时出错，请检查磁盘空间或权限。
    pause
    exit /b 1
)

powershell -NoProfile -ExecutionPolicy Bypass -Command ^
  "$ws = New-Object -ComObject WScript.Shell; " ^
  "$lnkPath = Join-Path ([Environment]::GetFolderPath('Desktop')) 'Voice Assistant.lnk'; " ^
  "$lnk = $ws.CreateShortcut($lnkPath); " ^
  "$target = Join-Path $env:LOCALAPPDATA 'Programs\VoiceAssistant\voice-assistant.exe'; " ^
  "$lnk.TargetPath = $target; " ^
  "$lnk.WorkingDirectory = Split-Path $target; " ^
  "$lnk.Description = 'DualVoice Rust Offline Voice Assistant'; " ^
  "$lnk.Save()"

if errorlevel 1 (
    echo 已复制文件，但创建桌面快捷方式失败，可直接运行:
    echo   %DEST%\voice-assistant.exe
) else (
    echo 部署完成，已创建桌面快捷方式 "Voice Assistant"。
)

echo 正在启动语音助手...
cd /d "%DEST%"
start "" "%DEST%\voice-assistant.exe"
echo.
echo 可关闭本窗口。配置与日志位于 %LOCALAPPDATA%\VoiceAssistant
pause
endlocal
