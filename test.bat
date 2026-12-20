@echo off
REM Copyright (C) 2026 JuanenRac (Electro Hobby 3D) <electrohobby3d@gmail.com>
REM GPL-3.0-or-later - see LICENSE
REM HYDRA-UMC-ORCHESTRATOR test launcher: the tests and the checks of build-test, shown in a live panel; the version is never changed. GPL-3.0-or-later.
set "PRETTY_MODE=test"
call "%~dp0build-test.bat" %*
exit /b %ERRORLEVEL%
