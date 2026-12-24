# Runs the end-to-end tests with the rights of a normal user.
# WebView2 ignores debugging options in elevated programs, and everything on a GitHub runner is elevated.
$log = "$env:RUNNER_TEMP\e2e.log"
$code = "$env:RUNNER_TEMP\e2e.code"
$command = "$env:RUNNER_TEMP\e2e.cmd"

icacls src-tauri\target\release\rpuk-screenshot-cropper.exe /setintegritylevel medium
Set-Content $command -Encoding ascii -Value @"
@set "PATH=$env:PATH"
@set CI=true
@cd /d "$PWD"
@call npx playwright test --config playwright.config.js --output "%TEMP%\e2e-results" > "$log" 2>&1
@> "$code" echo %ERRORLEVEL%
"@
runas /trustlevel:0x20000 $command

for ($i = 0; $i -lt 480 -and !(Test-Path $code); $i++) { Start-Sleep 1 }
if (Test-Path $log) { Get-Content $log -Encoding utf8 }
if (!(Test-Path $code)) { throw 'The end-to-end tests did not finish.' }
Start-Sleep 1
exit [int](Get-Content $code)
