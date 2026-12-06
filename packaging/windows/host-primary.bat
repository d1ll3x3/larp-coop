@echo off
setlocal EnableExtensions
cd /d "%~dp0"
title larp-coop - host (primary protagonist)
rem Usage: double-click, or  host-primary.bat <secret>

rem Default secret when you just press Enter (change it here if you like):
set "DEFAULT_SECRET=change-this-secret"

set "SECRET=%~1"

echo ============================================================
echo  larp-coop - host the session (you play PRIMARY)
echo ============================================================
echo.
if "%SECRET%"=="" set /p "SECRET=Session secret [Enter = %DEFAULT_SECRET%]: "
if "%SECRET%"=="" set "SECRET=%DEFAULT_SECRET%"

echo.
echo  Give the other player ONE of these addresses and the secret:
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
echo  Keep this window open while you play; Ctrl+C to quit.
echo.
"%~dp0coop-bridge.exe" host --port 27060 --secret "%SECRET%" --name Player1 --role primary

echo.
echo  coop-bridge has stopped. Any error is shown above.
pause
