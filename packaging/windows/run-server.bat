@echo off
setlocal EnableExtensions
cd /d "%~dp0"
title larp-coop v2 - Dedicated Server
rem Usage: double-click, or  run-server.bat <secret> [port]

set "DEFAULT_SECRET=change-this-secret"
set "SECRET=%~1"
set "PORT=%~2"
if "%PORT%"=="" set "PORT=27060"

echo ============================================================
echo  larp-coop v2 - Dedicated Authoritative Server
echo ============================================================
echo.
if "%SECRET%"=="" set /p "SECRET=Session secret [Enter = %DEFAULT_SECRET%]: "
if "%SECRET%"=="" set "SECRET=%DEFAULT_SECRET%"

echo.
for /f "tokens=2 delims=:" %%i in ('ipconfig ^| findstr /c:"IPv4"') do echo    Local network:%%i
echo  Listening on UDP 0.0.0.0:%PORT%. Ctrl+C to quit.
echo.
"%~dp0coop-server.exe" --bind "0.0.0.0:%PORT%" --secret "%SECRET%" --max-players 4 --log "%~dp0server.log"

echo.
echo  coop-server has stopped.
pause
