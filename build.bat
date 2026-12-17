@echo off
setlocal EnableExtensions DisableDelayedExpansion
chcp 65001 >nul
cd /d "%~dp0" || exit /b 1

:: Usage: build.bat [release|debug|installer]
:: Builds the native MSVC executable without code signing; installer also packages it with Inno Setup.
for %%A in (--help -h) do if /i "%~1"=="%%A" (
  echo Usage: build.bat [release^|debug^|installer]
  echo Default: release. Builds weft.exe for native x64 or ARM64.
  echo installer: release build plus an unsigned Inno Setup installer, written to the target directory.
  exit /b 0
)
:: Release uses the same size-optimized profile overrides as the official Windows bundle.
set "PROFILE_FLAG=--release"
set "PROFILE_DIR=release"
set "CONFIG_FLAG=--config .cargo/bundle-config.toml"
set "BUILD_INSTALLER="
if /i "%~1"=="debug" (
  set "PROFILE_FLAG="
  set "PROFILE_DIR=debug"
  set "CONFIG_FLAG="
  set "CARGO_INCREMENTAL=0"
  set "CARGO_PROFILE_DEV_INCREMENTAL=false"
  set "CARGO_PROFILE_DEV_DEBUG=line-tables-only"
) else if /i "%~1"=="installer" (
  set "BUILD_INSTALLER=1"
) else if not "%~1"=="" if /i not "%~1"=="release" (
  echo [ERROR] Invalid arguments. Use build.bat [release^|debug^|installer].
  exit /b 1
)
if not "%~2"=="" (
  echo [ERROR] Invalid arguments. Use build.bat [release^|debug^|installer].
  exit /b 1
)
if /i "%PROFILE_DIR%"=="release" set "CARGO_PROFILE_RELEASE_PANIC=abort"
if /i "%PROFILE_DIR%"=="release" set "CARGO_PROFILE_RELEASE_DEBUG=0"
if /i "%PROCESSOR_ARCHITECTURE%"=="ARM64" (
  set "BUILD_ARCH=arm64"
  set "RUST_ARCH=aarch64"
  set "VC_COMPONENT=ARM64"
) else (
  set "BUILD_ARCH=x64"
  set "RUST_ARCH=x86_64"
  set "VC_COMPONENT=x86.x64"
)
set "BUILD_TARGET=%RUST_ARCH%-pc-windows-msvc"
if not defined CARGO_TARGET_DIR set "CARGO_TARGET_DIR=%~dp0target"

if exist "%USERPROFILE%\.cargo\bin\cargo.exe" (
  set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"
)

:: VS_DEV_CMD may be set by the caller for a custom Visual Studio installation.
set "VSWHERE=%ProgramFiles(x86)%\Microsoft Visual Studio\Installer\vswhere.exe"
if not defined VS_DEV_CMD if exist "%VSWHERE%" (
  for /f "usebackq delims=" %%I in (`"%VSWHERE%" -all -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.%VC_COMPONENT% -property installationPath 2^>nul`) do (
    if exist "%%I\Common7\Tools\VsDevCmd.bat" set "VS_DEV_CMD=%%I\Common7\Tools\VsDevCmd.bat"
  )
)
for %%E in (Enterprise Professional Community BuildTools) do (
  if not defined VS_DEV_CMD if exist "%ProgramFiles%\Microsoft Visual Studio\2022\%%E\Common7\Tools\VsDevCmd.bat" set "VS_DEV_CMD=%ProgramFiles%\Microsoft Visual Studio\2022\%%E\Common7\Tools\VsDevCmd.bat"
  if not defined VS_DEV_CMD if exist "%ProgramFiles(x86)%\Microsoft Visual Studio\2022\%%E\Common7\Tools\VsDevCmd.bat" set "VS_DEV_CMD=%ProgramFiles(x86)%\Microsoft Visual Studio\2022\%%E\Common7\Tools\VsDevCmd.bat"
)
if not defined VS_DEV_CMD (
  echo [ERROR] Visual Studio C++ build tools were not found.
  echo         Install Desktop development with C++, Windows SDK and %BUILD_ARCH% Spectre-mitigated libs.
  echo         For a custom installation, set VS_DEV_CMD to the full path of VsDevCmd.bat.
  exit /b 1
)
if not exist "%VS_DEV_CMD%" (
  echo [ERROR] VsDevCmd.bat does not exist: "%VS_DEV_CMD%"
  exit /b 1
)
echo [INFO] Initializing MSVC via: "%VS_DEV_CMD%"
call "%VS_DEV_CMD%" -no_logo -arch=%BUILD_ARCH% -host_arch=%BUILD_ARCH%
if errorlevel 1 (
  echo [ERROR] Failed to initialize the MSVC environment.
  exit /b 1
)
:: Some developer scripts change the working directory.
cd /d "%~dp0" || exit /b 1

:: Fail early for the dependency that otherwise panics in msvc_spectre_libs.
if not defined VCToolsInstallDir (
  echo [ERROR] VCToolsInstallDir is missing. Repair the MSVC C++ toolchain installation.
  exit /b 1
)
if not exist "%VCToolsInstallDir%lib\spectre\%BUILD_ARCH%\libcmt.lib" (
  echo [ERROR] Spectre-mitigated %BUILD_ARCH% libraries are missing for the active MSVC toolset.
  echo         Expected: "%VCToolsInstallDir%lib\spectre\%BUILD_ARCH%\libcmt.lib"
  echo         Open Visual Studio Installer, select this installation, then Modify / Individual components.
  echo         Install MSVC %BUILD_ARCH% Spectre-mitigated libs matching toolset %VCToolsVersion%.
  echo         Component ID for the latest toolset: Microsoft.VisualStudio.Component.VC.Runtimes.%VC_COMPONENT%.Spectre
  echo         Complete any pending installation or restart, then run this script again.
  exit /b 1
)

:: Prefer VS CMake over a MinGW/MSYS version if VS provides it.
if exist "%VSINSTALLDIR%Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe" (
  set "PATH=%VSINSTALLDIR%Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin;%PATH%"
)
for %%T in (cargo.exe rustc.exe cl.exe link.exe rc.exe cmake.exe) do (
  where.exe %%T >nul 2>&1
  if errorlevel 1 (
    echo [ERROR] Required tool not found in PATH: %%T
    echo         Install Rust, the MSVC C++ tools, Windows SDK and CMake.
    exit /b 1
  )
)
if /i "%PROFILE_DIR%"=="release" (
  if defined GPUI_FXC_PATH (
    if not exist "%GPUI_FXC_PATH%" (
      echo [ERROR] GPUI_FXC_PATH does not point to an existing fxc.exe.
      exit /b 1
    )
  ) else (
    where.exe fxc.exe >nul 2>&1
    if errorlevel 1 (
      echo [ERROR] fxc.exe is required for release shaders. Install the Windows SDK.
      echo         Alternatively, set GPUI_FXC_PATH to the full path of fxc.exe.
      exit /b 1
    )
  )
)
:: Check installer prerequisites before the long Cargo build.
if defined BUILD_INSTALLER call :prepare_installer || exit /b 1

:: RUSTFLAGS overrides the required Windows flags in .cargo/config.toml.
:: Leave project flags intact; do not inject target-cpu=native here.
if defined RUSTFLAGS echo [WARNING] RUSTFLAGS is set and overrides the project's required Windows rustflags.
if defined CARGO_ENCODED_RUSTFLAGS echo [WARNING] CARGO_ENCODED_RUSTFLAGS is set and overrides the project's required Windows rustflags.

echo [INFO] Checking the Rust toolchain selected by rust-toolchain.toml...
cargo --version
if errorlevel 1 (
  echo [ERROR] The Rust toolchain selected by rust-toolchain.toml is unavailable.
  echo         Install that toolchain with rustup, or explicitly select a compatible one using RUSTUP_TOOLCHAIN.
  exit /b 1
)
:: cli.exe sits next to weft.exe; Weft uses it as the askpass helper for SSH and Git prompts.
echo [INFO] Building weft.exe and cli.exe [%PROFILE_DIR%, %BUILD_TARGET%] with CPU headroom...
:: Set affinity before Cargo starts so its compiler and linker children inherit the restricted CPU set.
:: Round down to at most 80%% of available logical processors, with a minimum of one.
:: The job also caps CPU time at 80%%; keep its handle open until Cargo exits.
powershell.exe -NoProfile -NonInteractive -Command ^
  "$ErrorActionPreference = 'Stop';" ^
  "try {" ^
  "  $process = [System.Diagnostics.Process]::GetCurrentProcess();" ^
  "  $originalAffinity = $process.ProcessorAffinity.ToInt64();" ^
  "  $availableCpus = @(for ($cpu = 0; $cpu -lt ([IntPtr]::Size * 8); $cpu++) { if (($originalAffinity -band (1L -shl $cpu)) -ne 0) { $cpu } });" ^
  "  $jobs = [Math]::Max(1, [int][Math]::Floor($availableCpus.Count * 0.8));" ^
  "  $buildAffinity = 0L; for ($i = 0; $i -lt $jobs; $i++) { $buildAffinity = $buildAffinity -bor (1L -shl $availableCpus[$i]) };" ^
  "  $process.ProcessorAffinity = [IntPtr]$buildAffinity;" ^
  "  $source = 'using System; using System.ComponentModel; using System.Runtime.InteropServices; public static class BuildCpuLimit { ' +" ^
  "    '[StructLayout(LayoutKind.Sequential)] struct CpuRate { public uint Flags; public uint Rate; } ' +" ^
  "    '[DllImport(QUOTEkernel32.dllQUOTE, SetLastError=true, CharSet=CharSet.Unicode)] static extern IntPtr CreateJobObject(IntPtr attributes, string name); ' +" ^
  "    '[DllImport(QUOTEkernel32.dllQUOTE, SetLastError=true)] static extern bool SetInformationJobObject(IntPtr job, int infoClass, ref CpuRate info, uint length); ' +" ^
  "    '[DllImport(QUOTEkernel32.dllQUOTE, SetLastError=true)] static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process); ' +" ^
  "    '[DllImport(QUOTEkernel32.dllQUOTE)] static extern IntPtr GetCurrentProcess(); ' +" ^
  "    '[DllImport(QUOTEkernel32.dllQUOTE)] public static extern bool CloseHandle(IntPtr handle); ' +" ^
  "    'public static IntPtr Apply() { IntPtr job = CreateJobObject(IntPtr.Zero, null); if (job == IntPtr.Zero) throw new Win32Exception(Marshal.GetLastWin32Error()); ' +" ^
  "    'try { CpuRate info = new CpuRate { Flags = 5, Rate = 8000 }; if (!SetInformationJobObject(job, 15, ref info, 8)) throw new Win32Exception(Marshal.GetLastWin32Error()); ' +" ^
  "    'if (!AssignProcessToJobObject(job, GetCurrentProcess())) throw new Win32Exception(Marshal.GetLastWin32Error()); return job; } catch { CloseHandle(job); throw; } } }';" ^
  "  Add-Type -TypeDefinition $source.Replace('QUOTE', [string][char]34);" ^
  "  $job = [BuildCpuLimit]::Apply();" ^
  "  try {" ^
  "    Write-Host ('[INFO] Build CPU affinity: {0}/{1} logical processors; Cargo jobs: {0}; CPU time cap: 80%%.' -f $jobs, $availableCpus.Count);" ^
  "    $cargoArgs = @(); if ($env:CONFIG_FLAG) { $cargoArgs += @('--config', '.cargo/bundle-config.toml') };" ^
  "    $cargoArgs += 'build'; if ($env:PROFILE_FLAG) { $cargoArgs += $env:PROFILE_FLAG };" ^
  "    $cargoArgs += @('--jobs', $jobs, '--target', $env:BUILD_TARGET, '-p', 'zed', '--bin', 'weft', '-p', 'cli', '--bin', 'cli');" ^
  "    & cargo.exe @cargoArgs; $buildExitCode = $LASTEXITCODE;" ^
  "  } finally { [BuildCpuLimit]::CloseHandle($job) | Out-Null };" ^
  "  exit $buildExitCode;" ^
  "} catch { [Console]::Error.WriteLine('[ERROR] Failed to run CPU-limited build: ' + $_.Exception.Message); exit 1 }"
if errorlevel 1 (
  echo [ERROR] Build failed. See the Cargo diagnostics above.
  exit /b 1
)
echo.
echo [INFO] Build succeeded. Executables:
echo         "%CARGO_TARGET_DIR%\%BUILD_TARGET%\%PROFILE_DIR%\weft.exe"
echo         "%CARGO_TARGET_DIR%\%BUILD_TARGET%\%PROFILE_DIR%\cli.exe"
if defined BUILD_INSTALLER call :build_installer || exit /b 1
exit /b 0

:prepare_installer
if defined ISCC_PATH if not exist "%ISCC_PATH%" (
  echo [ERROR] ISCC_PATH does not point to an existing ISCC.exe.
  exit /b 1
)
for %%P in ("%ProgramFiles(x86)%\Inno Setup 6\ISCC.exe" "%LOCALAPPDATA%\Programs\Inno Setup 6\ISCC.exe" "%ProgramFiles%\Inno Setup 7\ISCC.exe" "%ProgramFiles(x86)%\Inno Setup 7\ISCC.exe" "%LOCALAPPDATA%\Programs\Inno Setup 7\ISCC.exe") do if not defined ISCC_PATH if exist "%%~P" set "ISCC_PATH=%%~P"
if not defined ISCC_PATH for /f "delims=" %%I in ('where.exe ISCC.exe 2^>nul') do if not defined ISCC_PATH set "ISCC_PATH=%%I"
if not defined ISCC_PATH (
  echo [ERROR] Inno Setup ISCC.exe was not found. Download Inno Setup 6 or 7 from https://jrsoftware.org/isdl.php
  echo         Alternatively, set ISCC_PATH to the full path of ISCC.exe.
  exit /b 1
)

:: Same precedence as crates/release_channel: ZED_RELEASE_CHANNEL overrides crates\zed\RELEASE_CHANNEL at compile time.
set "RELEASE_CHANNEL_NAME=%ZED_RELEASE_CHANNEL%"
if not defined RELEASE_CHANNEL_NAME for /f "usebackq tokens=1" %%C in ("crates\zed\RELEASE_CHANNEL") do if not defined RELEASE_CHANNEL_NAME set "RELEASE_CHANNEL_NAME=%%C"
:: Values mirror script/bundle-windows.ps1. APP_MUTEX must match app_identifier() in crates/release_channel/src/lib.rs.
if /i "%RELEASE_CHANNEL_NAME%"=="stable" (
  set "APP_ID={{6B99578B-12A5-4722-8907-4E25D115EFC3}"
  set "APP_ICON_NAME=app-icon"
  set "APP_NAME=Weft"
  set "APP_MUTEX=Weft-Editor-Stable-Instance-Mutex"
  set "REG_VALUE_NAME=Weft"
  set "APP_USER_ID=jy.Weft"
  set "SHELL_NAME_SHORT=W&eft"
) else if /i "%RELEASE_CHANNEL_NAME%"=="preview" (
  set "APP_ID={{00CF8D9E-FC7F-44DF-A78C-939C29E9B5EF}"
  set "APP_ICON_NAME=app-icon-preview"
  set "APP_NAME=Weft Preview"
  set "APP_MUTEX=Weft-Editor-Preview-Instance-Mutex"
  set "REG_VALUE_NAME=WeftPreview"
  set "APP_USER_ID=jy.Weft.Preview"
  set "SHELL_NAME_SHORT=W&eft Preview"
) else if /i "%RELEASE_CHANNEL_NAME%"=="nightly" (
  set "APP_ID={{531D8191-A5C4-44C2-B490-8620FD6C2303}"
  set "APP_ICON_NAME=app-icon-nightly"
  set "APP_NAME=Weft Nightly"
  set "APP_MUTEX=Weft-Editor-Nightly-Instance-Mutex"
  set "REG_VALUE_NAME=WeftNightly"
  set "APP_USER_ID=jy.Weft.Nightly"
  set "SHELL_NAME_SHORT=W&eft Nightly"
) else if /i "%RELEASE_CHANNEL_NAME%"=="dev" (
  set "APP_ID={{39049827-8315-4E5C-9753-D07AEA663435}"
  set "APP_ICON_NAME=app-icon-dev"
  set "APP_NAME=Weft"
  set "APP_MUTEX=Weft-Editor-Dev-Instance-Mutex"
  set "REG_VALUE_NAME=WeftDev"
  set "APP_USER_ID=jy.Weft.Dev"
  set "SHELL_NAME_SHORT=W&eft"
) else (
  echo [ERROR] Unknown release channel "%RELEASE_CHANNEL_NAME%". Expected stable, preview, nightly or dev.
  exit /b 1
)

set "APP_VERSION="
for /f "usebackq tokens=2 delims== " %%V in (`findstr /b /c:"version = " "crates\zed\Cargo.toml"`) do if not defined APP_VERSION set "APP_VERSION=%%~V"
if not defined APP_VERSION (
  echo [ERROR] Could not read the package version from crates\zed\Cargo.toml.
  exit /b 1
)
echo [INFO] Installer: %APP_NAME% %APP_VERSION%, Inno Setup at "%ISCC_PATH%"
exit /b 0

:build_installer
set "BUILD_OUTPUT_DIR=%CARGO_TARGET_DIR%\%BUILD_TARGET%\%PROFILE_DIR%"
set "INNO_DIR=%CARGO_TARGET_DIR%\inno\%RUST_ARCH%"
set "AGS_DIR=%CARGO_TARGET_DIR%\amd_ags"
set "AGS_DLL=%AGS_DIR%\AGS_SDK-6.3.0\ags_lib\lib\amd_ags_x64.dll"
:: The zed build script downloads ConPTY next to weft.exe but only warns when that fails.
for %%F in (weft.exe cli.exe conpty.dll OpenConsole.exe) do if not exist "%BUILD_OUTPUT_DIR%\%%F" (
  echo [ERROR] Missing build output: "%BUILD_OUTPUT_DIR%\%%F"
  exit /b 1
)

echo [INFO] Staging installer files in "%INNO_DIR%"...
if exist "%INNO_DIR%" rmdir /s /q "%INNO_DIR%"
if exist "%INNO_DIR%" (
  echo [ERROR] Failed to clean "%INNO_DIR%". Close any program using it and try again.
  exit /b 1
)
xcopy "crates\zed\resources\windows" "%INNO_DIR%" /e /i /q /y >nul || goto :stage_failed
if not exist "%INNO_DIR%\bin" mkdir "%INNO_DIR%\bin" || goto :stage_failed
mkdir "%INNO_DIR%\%BUILD_ARCH%" || goto :stage_failed
copy /y "%BUILD_OUTPUT_DIR%\weft.exe" "%INNO_DIR%\Weft.exe" >nul || goto :stage_failed
:: cli.exe is the "weft" command on PATH; zed.sh is its wrapper for Git Bash and WSL.
copy /y "%BUILD_OUTPUT_DIR%\cli.exe" "%INNO_DIR%\bin\weft.exe" >nul || goto :stage_failed
move /y "%INNO_DIR%\zed.sh" "%INNO_DIR%\bin\weft" >nul || goto :stage_failed
copy /y "%BUILD_OUTPUT_DIR%\conpty.dll" "%INNO_DIR%\conpty.dll" >nul || goto :stage_failed
copy /y "%BUILD_OUTPUT_DIR%\OpenConsole.exe" "%INNO_DIR%\%BUILD_ARCH%\OpenConsole.exe" >nul || goto :stage_failed
if "%BUILD_ARCH%"=="arm64" goto :compile_installer

:: AMD GPU Services is optional at runtime; it is only used to report AMD driver versions.
:: Keep the version in sync with crates/gpui_windows/src/directx_renderer.rs.
if exist "%AGS_DLL%" goto :ags_ready
echo [INFO] Downloading AMD AGS SDK v6.3.0...
powershell.exe -NoProfile -NonInteractive -Command ^
  "$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue';" ^
  "[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12;" ^
  "New-Item -ItemType Directory -Path $env:AGS_DIR -Force | Out-Null;" ^
  "$zip = Join-Path $env:AGS_DIR 'AGS_SDK-6.3.0.zip';" ^
  "Invoke-WebRequest -Uri 'https://codeload.github.com/GPUOpen-LibrariesAndSDKs/AGS_SDK/zip/refs/tags/v6.3.0' -OutFile $zip;" ^
  "Expand-Archive -Path $zip -DestinationPath $env:AGS_DIR -Force;" ^
  "Remove-Item -Path $zip"
if errorlevel 1 (
  echo [ERROR] Failed to download the AMD AGS SDK.
  exit /b 1
)
if not exist "%AGS_DLL%" (
  echo [ERROR] amd_ags_x64.dll was not found in the AMD AGS SDK: "%AGS_DLL%"
  exit /b 1
)
:ags_ready
copy /y "%AGS_DLL%" "%INNO_DIR%\amd_ags_x64.dll" >nul || goto :stage_failed

:compile_installer
echo [INFO] Compiling the installer with Inno Setup...
"%ISCC_PATH%" "%INNO_DIR%\zed.iss" ^
  "/dAppId=%APP_ID%" ^
  "/dAppIconName=%APP_ICON_NAME%" ^
  "/dOutputDir=%CARGO_TARGET_DIR%" ^
  "/dAppSetupName=Weft-%RUST_ARCH%" ^
  "/dAppName=%APP_NAME%" ^
  "/dAppDisplayName=%APP_NAME%" ^
  "/dRegValueName=%REG_VALUE_NAME%" ^
  "/dAppMutex=%APP_MUTEX%" ^
  "/dAppExeName=Weft" ^
  "/dResourcesDir=%INNO_DIR%" ^
  "/dShellNameShort=%SHELL_NAME_SHORT%" ^
  "/dAppUserId=%APP_USER_ID%" ^
  "/dVersion=%APP_VERSION%" ^
  "/dSourceDir=%CD%"
if errorlevel 1 (
  echo [ERROR] Inno Setup failed to compile the installer. See the ISCC output above.
  exit /b 1
)
echo.
echo [INFO] Installer succeeded: "%CARGO_TARGET_DIR%\Weft-%RUST_ARCH%.exe"
exit /b 0

:stage_failed
echo [ERROR] Failed to stage installer files in "%INNO_DIR%".
exit /b 1
