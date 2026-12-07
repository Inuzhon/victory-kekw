@echo off
setlocal EnableExtensions DisableDelayedExpansion
set "ENGINE=%~dp0target\release\victory.exe"
if not exist "%ENGINE%" (
  echo Build VIctory with cargo build --locked --release -p victory. 1>&2
  exit /b 2
)
"%ENGINE%" play --env-file "%~dp0.env" --series-s --dlss ultraperformance --no-framegen-ready ^
  --set-default "VICTORY_GAME_DIR=%~dp0..\Game" ^
  --set-default "VICTORY_STREAMLINE_DIR=%~dp0nvidia-sdk\Streamline\bin\x64" ^
  --set-default VICTORY_PARTICLE_KNEE=0.012 ^
  --set VICTORY_VRAM_BUDGET_MB=10880 --set VICTORY_TEXTURE_ROOM_PERCENT=82 ^
  --set VICTORY_WINDOWS_BAR_MB=3072 --set VICTORY_CARD_WINDOWS_MB=0 --set VICTORY_WC_BAR=0 ^
  --set VICTORY_POOL_SPARES=1 --set VICTORY_TEXTURE_STAGING_IDLE_MS=8000 ^
  --set VICTORY_WINDOW_IDLE_MS=60000 --set VICTORY_GPU_MEMORY_LOG=1 --set VICTORY_WINDOWS_TILED=1 %*
exit /b %errorlevel%
