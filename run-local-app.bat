@echo off
setlocal

REM Never let build tools, Python or cloudflared inherit credentials from the
REM operator's shell. Desktop secrets are supplied later through stdin or a
REM private temporary token file.
set "ROBLOX_API_KEY="
set "TUNNEL_TOKEN="
set "TUNNEL_TOKEN_FILE="
set "TUNNEL_CRED_FILE="
set "TUNNEL_CRED_CONTENTS="
set "CLOUDFLARE_API_TOKEN="
set "CLOUDFLARE_API_KEY="
set "CLOUDFLARE_EMAIL="
set "CF_API_TOKEN="
set "TUNNEL_LOGLEVEL="
set "TUNNEL_LOGFILE="
set "TUNNEL_LOGDIRECTORY="
set "TUNNEL_OUTPUT="
set "TUNNEL_METRICS="
set "DISCORD_TOKEN="
set "DUCKDNS_TOKEN="
set "SECRET_ID="
set "SESSION_TOKEN_ID="
cd /d "%~dp0"

where python >nul 2>&1
if errorlevel 1 (
  where py >nul 2>&1
  if errorlevel 1 (
    echo Python 3.10 or newer with Tkinter is required.
    exit /b 1
  )
  set "PYTHON=py -3"
) else (
  set "PYTHON=python"
)

%PYTHON% -c "import tkinter" >nul 2>&1
if errorlevel 1 (
  echo Python's tkinter module is missing. Reinstall Python with Tcl/Tk enabled.
  exit /b 1
)

if not exist ".venv-local\Scripts\python.exe" (
  %PYTHON% -m venv .venv-local
  if errorlevel 1 exit /b %errorlevel%
)
set "PYTHON=.venv-local\Scripts\python.exe"
%PYTHON% -c "import tkinterdnd2" >nul 2>&1
if errorlevel 1 (
  %PYTHON% -m pip install --disable-pip-version-check --require-hashes ^
    --only-binary=:all: --no-cache-dir -r requirements-local-app.txt
  if errorlevel 1 exit /b %errorlevel%
)

where cargo >nul 2>&1
if not errorlevel 1 goto :build_bot

REM No Rust toolchain: releases publish the desktop app, which has the
REM bot inside it, so there is no separate bot to download here.
if exist "target\release\bot.exe" (
  echo Using the existing target\release\bot.exe; no cargo needed.
  goto :bot_ready
)
echo cargo was not found and target\release\bot.exe does not exist.
echo Releases ship the packaged app instead, which needs no build:
echo   https://github.com/hello29384/scprp-map-importer/releases/latest
echo Or install Rust from https://rustup.rs and rerun.
exit /b 1
goto :bot_ready

:build_bot
cargo build --release -p bot
if errorlevel 1 exit /b 1

:bot_ready

REM Fetch a pinned, checksum-verified cloudflared on first launch so the
REM app works without any manual setup.
where cloudflared >nul 2>&1
if not errorlevel 1 goto :cf_done
if exist "%~dp0cloudflared.exe" goto :cf_done
echo Installing cloudflared 2026.11.2 for the tunnel...
powershell -NoProfile -Command "$ProgressPreference='SilentlyContinue'; Invoke-WebRequest -Uri 'https://github.com/cloudflare/cloudflared/releases/download/2026.11.2/cloudflared-windows-amd64.exe' -OutFile '%~dp0cloudflared.exe'"
if errorlevel 1 exit /b 1
set "CF_ACTUAL="
for /f "delims=" %%H in ('powershell -NoProfile -Command "(Get-FileHash -Algorithm SHA256 '%~dp0cloudflared.exe').Hash.ToLower()"') do set "CF_ACTUAL=%%H"
if /i not "%CF_ACTUAL%"=="555b46c85582461d189cac30d14ad05480d612613801be9f110b8ce08c5b2113" (
  echo cloudflared checksum mismatch; refusing to install.
  del "%~dp0cloudflared.exe"
  exit /b 1
)
:cf_done

%PYTHON% local_app.py --bot target\release\bot.exe %*
