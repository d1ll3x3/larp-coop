@echo off
setlocal EnableExtensions
cd /d "%~dp0"
title larp-coop - status
echo  Status of the file shared by the game (larp_coop.dll) and coop-bridge.
echo  "game": what the DLL writes from inside the game; "bridge": what coop-bridge writes.
echo  Refreshed twice a second. Ctrl+C to quit.
echo.
"%~dp0coop-bridge.exe" inspect %*
echo.
pause
