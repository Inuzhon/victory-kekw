@echo off
setlocal
rem Faster profile: the NVIDIA view-heap remap is off (VICTORY_VIEW_REMAP=0),
rem which is ~3-5 fps faster but can bring back flickering/wrong bindless
rem textures. Everything else is the tuned profile from
rem %LOCALAPPDATA%\victory\victory-settings.txt.
if not defined VICTORY_CACHE_DIR if not defined VICTORY_HOME set "VICTORY_CACHE_DIR=%LOCALAPPDATA%\victory\cache\play"
if not defined VICTORY_PARTICLE_KNEE set "VICTORY_PARTICLE_KNEE=0.012"
set "VICTORY_STREAMLINE_DIR=%~dp0nvidia-sdk\Streamline\bin\x64"
"%~dp0target\release\victory.exe" play "%~dp0..\Game\game_scarlett_master.exe" --set VICTORY_VIEW_REMAP=0
exit /b %errorlevel%
