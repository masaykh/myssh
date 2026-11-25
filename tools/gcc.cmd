@echo off
rem gcc wrapper so cargo can use MSYS2 UCRT64 gcc without it being on the system PATH (cc1.exe needs its DLLs).
set "PATH=C:\tools\msys64\ucrt64\bin;%PATH%"
"C:\tools\msys64\ucrt64\bin\gcc.exe" %*
