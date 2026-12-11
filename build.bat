@echo off
chcp 65001 >nul
rem Mem Reduct RS — 编译并打包发行版
rem
rem 用法：
rem   build.bat          仅构建 amd64 并打包
rem   build.bat all      同时构建 amd64 与 arm64
rem
rem 前置条件：
rem   rustup target add x86_64-pc-windows-msvc aarch64-pc-windows-msvc
rem   arm64 需要 Visual Studio 勾选 “MSVC v143+ - ARM64 生成工具” 与 “Windows SDK (ARM64)”，
rem   否则会在链接阶段报 link.exe not found。
rem
rem 产物：
rem   dist\MemReductRS-<版本>-amd64.exe
rem   dist\MemReductRS-<版本>-arm64.exe（仅 all 模式）
rem   dist\MemReductRS-<版本>.zip

setlocal enabledelayedexpansion
cd /d "%~dp0"

rem 版本号取自 Cargo.toml 的 version 字段
set "VERSION=0.3.0"
for /f "tokens=2 delims== " %%v in ('findstr /b /c:"version = " Cargo.toml') do set "VERSION=%%~v"

set "ALL=0"
if /i "%~1"=="all" set "ALL=1"

echo === 版本 %VERSION% ===
echo.
echo === 构建 amd64 ===
cargo build --release --target x86_64-pc-windows-msvc
if errorlevel 1 goto fail

set "ARM64_OK=0"
if "%ALL%"=="1" (
    echo.
    echo === 构建 arm64 ===
    cargo build --release --target aarch64-pc-windows-msvc
    if errorlevel 1 (
        echo [警告] arm64 构建失败：请安装 Visual Studio 的 ARM64 生成工具与 Windows SDK 的 ARM64 组件。
    ) else (
        set "ARM64_OK=1"
    )
)

echo.
echo === 打包 ===
if not exist "dist" mkdir "dist"

copy /y "target\x86_64-pc-windows-msvc\release\memreduct-rs.exe" "dist\MemReductRS-%VERSION%-amd64.exe" >nul
if errorlevel 1 goto fail

if "%ARM64_OK%"=="1" copy /y "target\aarch64-pc-windows-msvc\release\memreduct-rs.exe" "dist\MemReductRS-%VERSION%-arm64.exe" >nul

copy /y "README.md" "dist\README.md" >nul

if exist "dist\MemReductRS-%VERSION%.zip" del /f /q "dist\MemReductRS-%VERSION%.zip"
powershell -NoProfile -ExecutionPolicy Bypass -Command "Compress-Archive -Path 'dist\*' -DestinationPath 'dist\MemReductRS-%VERSION%.zip' -Force"
if errorlevel 1 goto fail

echo.
echo 打包完成：
for %%f in ("dist\*.exe" "dist\*.zip") do echo   %%~nxf  %%~zf 字节
echo.
pause
exit /b 0

:fail
echo.
echo 构建失败，请检查上方输出。
pause
exit /b 1
