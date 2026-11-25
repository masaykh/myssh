@echo off
rem Compile-only cross C compiler for `cargo check --target x86_64-unknown-linux-gnu` (stub libc headers; never linked).
set "PATH=C:\tools\msys64\ucrt64\bin;%PATH%"
"C:\tools\msys64\ucrt64\bin\clang.exe" --target=x86_64-unknown-linux-gnu -isystem "%~dp0include" %*
