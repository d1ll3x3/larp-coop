@echo off
setlocal EnableExtensions
cd /d "%~dp0"
title larp-coop v2 - IPC Status
echo  Status of the v20 shared file between larp_coop.dll and coop-client.exe.
echo  Refreshed twice a second. Ctrl+C to quit.
echo.
"%~dp0coop-client.exe" inspect %*
echo.
pause
