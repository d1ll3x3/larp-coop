@echo off
setlocal EnableExtensions
cd /d "%~dp0"
title larp-coop - solo test with a bot
echo ============================================================
echo  larp-coop - solo test (no second player needed)
echo ============================================================
echo.
echo  Start the game with larp and the DLL installed. Within about 10 seconds
echo  you should see a bot (the secondary protagonist) walking around you.
echo  Two windows open: HOST and BOT. Close both to stop.
echo.
start "larp-coop HOST (Player1)" cmd /k ""%~dp0coop-bridge.exe" host --bind 127.0.0.1 --port 27060 --secret local-test --name Player1 --role primary"
timeout /t 2 /nobreak >nul
start "larp-coop BOT (CoopBot)" cmd /k ""%~dp0coop-bridge.exe" bot --target 127.0.0.1:27060 --secret local-test --name CoopBot --role secondary"
echo  Started. To see the status: check-status.bat
echo.
pause
