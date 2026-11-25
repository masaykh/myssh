@echo off
rem Compile-only cross C compiler for macOS cargo check.
set "PATH=C:\tools\msys64\ucrt64\bin;%PATH%"
"C:\tools\msys64\ucrt64\bin\clang.exe" --target=aarch64-apple-darwin -isystem "%~dp0include" %*
