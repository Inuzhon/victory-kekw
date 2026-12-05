@echo off
setlocal
call "%~dp0Load-LocalEnv.cmd"
rem Faster profile: the NVIDIA view-heap remap is off (VICTORY_VIEW_REMAP=0),
rem which is ~3-5 fps faster but can bring back flickering/wrong bindless
rem textures. Everything else is the tuned profile from
rem %LOCALAPPDATA%\victory\victory-settings.txt.
if not defined VICTORY_CACHE_DIR if not defined VICTORY_HOME (
  echo Set VICTORY_CACHE_DIR in .env or the environment. 1>&2
  exit /b 3
)
if not defined VICTORY_GAME_DIR set "VICTORY_GAME_DIR=%~dp0..\Game"
if not defined VICTORY_PARTICLE_KNEE set "VICTORY_PARTICLE_KNEE=0.012"
if not defined VICTORY_STREAMLINE_DIR set "VICTORY_STREAMLINE_DIR=%~dp0nvidia-sdk\Streamline\bin\x64"
set "GAME=%VICTORY_GAME_DIR%\game_scarlett_master.exe"
set "ENGINE=%~dp0target\release\victory.exe"
if not exist "%GAME%" (
  echo Set VICTORY_GAME_DIR to the folder containing game_scarlett_master.exe. 1>&2
  exit /b 2
)
if not exist "%ENGINE%" (
  echo Build VIctory with cargo build --locked --release -p victory. 1>&2
  exit /b 2
)
"%ENGINE%" play "%GAME%" --set VICTORY_VIEW_REMAP=0
exit /b %errorlevel%
