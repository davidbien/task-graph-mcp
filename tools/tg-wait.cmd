@echo off
where py >nul 2>nul
if %errorlevel%==0 (
  py -3 "%~dp0tg-wait" %*
  exit /b %errorlevel%
)
python "%~dp0tg-wait" %*
