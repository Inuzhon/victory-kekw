@echo off
setlocal
call "%~dp0Load-LocalEnv.cmd"
rem Starts the title with the tuned settings written in
rem %LOCALAPPDATA%\victory\victory-settings.txt (Series S, DLSS Ultra Performance,
rem frame generation off, ray tracing off, the light estimate off).
rem The settings file is what `victory play` reads; F1 saves to the same file.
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
if not exist "%VICTORY_STREAMLINE_DIR%\sl.interposer.dll" (
  echo No NVIDIA Streamline files in "%VICTORY_STREAMLINE_DIR%".
  echo Run Get-NVIDIA-DLSS.cmd in this folder once, or start without DLSS.
)
"%ENGINE%" play "%GAME%"
exit /b %errorlevel%
