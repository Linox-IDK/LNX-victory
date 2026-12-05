@echo off
rem Downloads the AMD files that FSR upscaling and frame generation need (about 90 MB) from AMD's own GitHub
rem (the FidelityFX SDK) and puts them where the launcher looks for them (amd-sdk\ in this folder).
rem Run it once. They are AMD's files under AMD's licence, which is saved beside them; this repository
rem does not contain them. FSR does the upscaling on cards without DLSS (GTX, Radeon, Arc) and the
rem frame generation on cards without DLSS frame generation.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\get-amd-fsr.ps1" %*
echo.
pause
