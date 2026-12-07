@echo off
setlocal EnableExtensions
cd /d "%~dp0"
title larp-coop v2 - Connect to Server
rem Usage: double-click, or  join-secondary.bat <server-ip[:port]> <secret>

set "HOSTIP=%~1"
set "SECRET=%~2"

echo ============================================================
echo  larp-coop v2 - Connect to Server
echo ============================================================
echo.
echo  First: start the game with larp and mods\larp_coop.dll installed.
echo  The server address: Tailscale IP (100.x.y.z), LAN IP, or VPS IP.
echo.
if "%HOSTIP%"=="" set /p "HOSTIP=Server address: "
if "%HOSTIP%"=="" (
  echo.
  echo  ERROR: the server address is missing.
  goto done
)
if "%SECRET%"=="" set /p "SECRET=Session secret (the same as the server's): "
if "%SECRET%"=="" (
  echo.
  echo  ERROR: the session secret is missing.
  goto done
)

set "TARGET=%HOSTIP%"
echo %TARGET%| find ":" >nul || set "TARGET=%HOSTIP%:27060"

echo.
echo  Connecting to %TARGET% as Player2...
echo  (keep this window open while you play; Ctrl+C to quit)
echo.
"%~dp0coop-client.exe" --server "%TARGET%" --secret "%SECRET%" --name Player2 --role auto --log "%~dp0client.log"

:done
echo.
echo  coop-client has stopped. Any error is shown above.
pause
