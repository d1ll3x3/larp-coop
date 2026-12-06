@echo off
setlocal EnableExtensions
cd /d "%~dp0"
title larp-coop - join (secondary protagonist)
rem Usage: double-click, or  join-secondary.bat <host-ip[:port]> <secret>

set "HOSTIP=%~1"
set "SECRET=%~2"

echo ============================================================
echo  larp-coop - join the host's session (you play SECONDARY)
echo ============================================================
echo.
echo  First: start the game with larp and mods\larp_coop.dll installed.
echo  The host's address: their Tailscale IP (100.x.y.z) or public IP.
echo.
if "%HOSTIP%"=="" set /p "HOSTIP=Host address: "
if "%HOSTIP%"=="" (
  echo.
  echo  ERROR: the host address is missing.
  goto done
)
if "%SECRET%"=="" set /p "SECRET=Session secret (the same as the host's): "
if "%SECRET%"=="" (
  echo.
  echo  ERROR: the session secret is missing.
  goto done
)

set "TARGET=%HOSTIP%"
echo %TARGET%| find ":" >nul || set "TARGET=%HOSTIP%:27060"

echo.
echo  Connecting to %TARGET% as Player2 (secondary protagonist)...
echo  (keep this window open while you play; Ctrl+C to quit)
echo.
"%~dp0coop-bridge.exe" join "%TARGET%" --secret "%SECRET%" --name Player2 --role secondary

:done
echo.
echo  coop-bridge has stopped. Any error is shown above.
pause
