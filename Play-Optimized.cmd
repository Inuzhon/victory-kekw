@echo off
setlocal EnableExtensions DisableDelayedExpansion
set "TRACY_PORT=18086"
set "RUST_LOG=warn,victory_gpu::streamline=info,victory_gpu::host=info,victory_gpu::shadow=info"

set "ENGINE=%~dp0target\release\victory.exe"
if not exist "%ENGINE%" (
  echo Build VIctory with cargo build --locked --release -p victory. 1>&2
  exit /b 2
)

rem F1 and victory play share this file. The preset applies when a key is unset.
"%ENGINE%" play --env-file "%~dp0.env" --series-s --dlss ultraperformance --fps 30 ^
  --set-default "VICTORY_GAME_DIR=%~dp0..\Game" ^
  --set-default "VICTORY_STREAMLINE_DIR=%~dp0nvidia-sdk\Streamline\bin\x64" ^
  --set-default VICTORY_PARTICLE_KNEE=0.012 ^
  --set-default VICTORY_FOG_SCATTER=0.0625 ^
  --set-default VICTORY_MFG_UNLOCKER=0 --set-default VICTORY_ADVISOR_FIRST=0 ^
  --set-default VICTORY_PRELOAD=0 --set-default VICTORY_WC_NO_BACK=0 ^
  --set-default VICTORY_HEAP_FEED=1 --set-default VICTORY_MNK=1 ^
  --set-default VICTORY_CARD_METER=1 --set-default VICTORY_CARD_STEPS_LEARN=1 ^
  --set-default VICTORY_MCP=1 --set-default VICTORY_MCP_INSTANCE=play %*
exit /b %errorlevel%
