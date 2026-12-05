@echo off
rem Read only the local path settings this repository's launchers use.
if not exist "%~dp0.env" exit /b 0
for /f "usebackq eol=# tokens=1,* delims==" %%A in ("%~dp0.env") do (
  if /i "%%A"=="VICTORY_GAME_DIR" if not defined VICTORY_GAME_DIR set "VICTORY_GAME_DIR=%%B"
  if /i "%%A"=="VICTORY_CACHE_DIR" if not defined VICTORY_CACHE_DIR set "VICTORY_CACHE_DIR=%%B"
  if /i "%%A"=="VICTORY_BENCH_CACHE_ROOT" if not defined VICTORY_BENCH_CACHE_ROOT set "VICTORY_BENCH_CACHE_ROOT=%%B"
  if /i "%%A"=="VICTORY_STREAMLINE_DIR" if not defined VICTORY_STREAMLINE_DIR set "VICTORY_STREAMLINE_DIR=%%B"
)
exit /b 0
