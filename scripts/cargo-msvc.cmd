@echo off
rem Run cargo in the Microsoft C++ environment.
rem Needed on Windows because Git Bash shadows link.exe with its own link.
setlocal enabledelayedexpansion

set "VCVARS=%ProgramFiles(x86)%\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"
if exist "%VCVARS%" goto :run

set "VCVARS="
for /f "usebackq tokens=*" %%i in (`"%ProgramFiles(x86)%\Microsoft Visual Studio\Installer\vswhere.exe" -latest -prerelease -products * -property installationPath`) do (
  if exist "%%i\VC\Auxiliary\Build\vcvars64.bat" set "VCVARS=%%i\VC\Auxiliary\Build\vcvars64.bat"
)
if not defined VCVARS (
  echo Could not find the Visual Studio C++ build tools. 1>&2
  exit /b 1
)

:run
call "%VCVARS%"
if errorlevel 1 exit /b 1
"%USERPROFILE%\.cargo\bin\cargo.exe" %*
