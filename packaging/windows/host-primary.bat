@echo off
setlocal EnableExtensions
cd /d "%~dp0"
title larp-coop v2 - Host Server + Play
rem Usage: double-click, or  host-primary.bat <secret>

set "DEFAULT_SECRET=change-this-secret"
set "SECRET=%~1"

echo ============================================================
echo  larp-coop v2 - Host Server + Play
echo ============================================================
echo.
if "%SECRET%"=="" set /p "SECRET=Session secret [Enter = %DEFAULT_SECRET%]: "
if "%SECRET%"=="" set "SECRET=%DEFAULT_SECRET%"

echo.
echo  Give the other players ONE of these addresses and the secret:
set "TS="
where tailscale >nul 2>nul && set "TS=tailscale"
if not defined TS if exist "%ProgramFiles%\Tailscale\tailscale.exe" set "TS=%ProgramFiles%\Tailscale\tailscale.exe"
if defined TS (
  for /f "usebackq delims=" %%i in (`call "%TS%" ip -4 2^>nul`) do echo    Tailscale ^(recommended^): %%i
) else (
  echo    Tailscale: not installed ^(recommended: https://tailscale.com^)
)
for /f "tokens=2 delims=:" %%i in ('ipconfig ^| findstr /c:"IPv4"') do echo    Local network:%%i
echo    Public IP: your router's ^(forward UDP 27060 to this PC^)
echo.
echo  UDP port 27060. If Windows Firewall asks, click "Allow".
echo  Starting coop-server.exe and coop-client.exe... Ctrl+C to quit.
echo.
start "larp-coop server" /B "%~dp0coop-server.exe" --bind 0.0.0.0:27060 --secret "%SECRET%" --max-players 4 --log "%~dp0server.log"
timeout /t 1 /nobreak >nul
"%~dp0coop-client.exe" --server 127.0.0.1:27060 --secret "%SECRET%" --name Player1 --role primary --log "%~dp0client.log"

echo.
echo  coop-client has stopped. Stopping local coop-server...
taskkill /IM coop-server.exe /F >nul 2>nul
pause
