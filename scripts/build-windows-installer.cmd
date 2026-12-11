@echo off
rem Build the Windows installer with yt-dlp and ffmpeg inside.
rem The two binaries must be in src-tauri\resources.
setlocal
cd /d "%~dp0.."

if not exist "src-tauri\resources\yt-dlp.exe" (
  if exist "dist\Downhaul\yt-dlp.exe" (
    copy /y "dist\Downhaul\yt-dlp.exe" "src-tauri\resources\yt-dlp.exe" >nul
  ) else (
    echo Put yt-dlp.exe in src-tauri\resources first. 1>&2
    exit /b 1
  )
)
if not exist "src-tauri\resources\ffmpeg.exe" (
  if exist "dist\Downhaul\ffmpeg.exe" (
    copy /y "dist\Downhaul\ffmpeg.exe" "src-tauri\resources\ffmpeg.exe" >nul
  ) else (
    echo Put ffmpeg.exe in src-tauri\resources first. 1>&2
    exit /b 1
  )
)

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
call "%VCVARS%" >nul
if errorlevel 1 exit /b 1
set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"

call npx tauri build --bundles nsis
exit /b %errorlevel%
