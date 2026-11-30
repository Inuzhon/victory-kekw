@echo off
setlocal EnableExtensions DisableDelayedExpansion
if not defined VICTORY_GAME_DIR set "VICTORY_GAME_DIR=%~dp0..\Game"
set "game=%VICTORY_GAME_DIR%\game_scarlett_master.exe"
set "engine=%~dp0target\release\victory.exe"
if not exist "%game%" (
  echo Set VICTORY_GAME_DIR to the folder containing game_scarlett_master.exe. 1>&2
  exit /b 2
)
if not exist "%engine%" (
  echo Build the engine with cargo build --locked --release -p victory. 1>&2
  exit /b 2
)
if not defined VICTORY_STREAMLINE_DIR set "VICTORY_STREAMLINE_DIR=%~dp0nvidia-sdk\Streamline\bin\x64"
"%engine%" play "%game%" --set VICTORY_VIEW_REMAP=1 --set VICTORY_DIRECT_CONSTANTS=1 --set VICTORY_MESH_LAUNCH=1 --set VICTORY_WATCH_RESERVATION=1
exit /b %errorlevel%
