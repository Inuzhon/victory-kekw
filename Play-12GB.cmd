@echo off
setlocal EnableExtensions DisableDelayedExpansion
call "%~dp0Load-LocalEnv.cmd"
if not defined VICTORY_CACHE_DIR if not defined VICTORY_HOME (
  echo Set VICTORY_CACHE_DIR in .env or the environment. 1>&2
  exit /b 3
)
if not defined VICTORY_PARTICLE_KNEE set "VICTORY_PARTICLE_KNEE=0.012"
if not defined VICTORY_GAME_DIR set "VICTORY_GAME_DIR=%~dp0..\Game"
if not defined VICTORY_STREAMLINE_DIR set "VICTORY_STREAMLINE_DIR=%~dp0nvidia-sdk\Streamline\bin\x64"
set "game=%VICTORY_GAME_DIR%\game_scarlett_master.exe"
set "engine=%~dp0target\release\victory.exe"
if not exist "%game%" (
  echo Set VICTORY_GAME_DIR to the folder containing game_scarlett_master.exe. 1>&2
  exit /b 2
)
if not exist "%engine%" (
  echo Build VIctory with cargo build --locked --release -p victory. 1>&2
  exit /b 2
)
"%engine%" play "%game%" --series-s --dlss ultraperformance --no-framegen-ready ^
  --set VICTORY_VRAM_BUDGET_MB=10880 --set VICTORY_TEXTURE_ROOM_PERCENT=82 ^
  --set VICTORY_WINDOWS_BAR_MB=3072 --set VICTORY_CARD_WINDOWS_MB=0 --set VICTORY_WC_BAR=0 ^
  --set VICTORY_POOL_SPARES=1 --set VICTORY_TEXTURE_STAGING_IDLE_MS=8000 ^
  --set VICTORY_WINDOW_IDLE_MS=60000 --set VICTORY_GPU_MEMORY_LOG=1 --set VICTORY_WINDOWS_TILED=1
exit /b %errorlevel%
