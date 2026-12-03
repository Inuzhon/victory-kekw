@echo off
setlocal
rem Starts the title with the tuned settings written in
rem %LOCALAPPDATA%\victory\victory-settings.txt (Series S, DLSS Ultra Performance,
rem frame generation off, ray tracing off, the light estimate off).
rem The settings file is what `victory play` reads; F1 saves to the same file.
if not defined VICTORY_CACHE_DIR if not defined VICTORY_HOME set "VICTORY_CACHE_DIR=%LOCALAPPDATA%\victory\cache\play"
if not defined VICTORY_PARTICLE_KNEE set "VICTORY_PARTICLE_KNEE=0.012"
set "VICTORY_STREAMLINE_DIR=%~dp0nvidia-sdk\Streamline\bin\x64"
if not exist "%VICTORY_STREAMLINE_DIR%\sl.interposer.dll" (
  echo No NVIDIA Streamline files in "%VICTORY_STREAMLINE_DIR%".
  echo Run Get-NVIDIA-DLSS.cmd in this folder once, or start without DLSS.
)
"%~dp0target\release\victory.exe" play "%~dp0..\Game\game_scarlett_master.exe"
exit /b %errorlevel%
