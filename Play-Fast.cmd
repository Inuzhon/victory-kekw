@echo off
setlocal EnableExtensions DisableDelayedExpansion
rem Disabling the NVIDIA view-heap remap can bring back flickering or wrong bindless textures.
set "ENGINE=%~dp0target\release\victory.exe"
if not exist "%ENGINE%" (
  echo Build VIctory with cargo build --locked --release -p victory. 1>&2
  exit /b 2
)
"%ENGINE%" play --env-file "%~dp0.env" ^
  --set-default "VICTORY_GAME_DIR=%~dp0..\Game" ^
  --set-default "VICTORY_STREAMLINE_DIR=%~dp0nvidia-sdk\Streamline\bin\x64" ^
  --set-default VICTORY_PARTICLE_KNEE=0.012 --set VICTORY_VIEW_REMAP=0 %*
exit /b %errorlevel%
