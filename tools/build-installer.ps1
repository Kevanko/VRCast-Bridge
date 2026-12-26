# Builds the VRCast Bridge.exe installer and puts it into dist\staging\.
# Does not touch the repository root or any installed copy of the program.
# (ASCII only on purpose: Windows PowerShell 5.1 reads BOM-less files as ANSI.)
#
#   powershell -ExecutionPolicy Bypass -File tools/build-installer.ps1 [-Sign | -SkipHelpers]
#
# Needs: .NET SDK 9, Rust (cargo) for the window-capture helper, internet for
# NuGet/crates and plink. -SkipHelpers reuses tools\VRCast.AudioCapture.exe and
# tools\VRCast.WindowCapture.exe when both already exist. -Sign signs the result
# with the project certificate (tools/sign.ps1) - use it for releases.
# The version comes from package.json; set a new one: node tools/bump-version.mjs X.Y.Z
param([switch]$Sign, [switch]$SkipHelpers)
$ErrorActionPreference = 'Stop'
if ($Sign -and $SkipHelpers) { throw 'Cannot combine -Sign and -SkipHelpers. Signed builds must rebuild both capture helpers.' }
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Set-Location $root
function Step($text) { Write-Host "== $text" -ForegroundColor Cyan }
function Run($label, [scriptblock]$command) {
  & $command
  if ($LASTEXITCODE -ne 0) { throw "${label}: exit code $LASTEXITCODE" }
}

Step 'Checking tools'
if (-not (Get-Command dotnet -ErrorAction SilentlyContinue)) { throw 'dotnet not found. Install .NET SDK 9: https://dotnet.microsoft.com/download' }
$sdk = (& dotnet --list-sdks) -join ', '
Write-Host "dotnet SDK: $sdk"
if (-not ($sdk -match '(^|, )9\.')) { throw '.NET SDK 9 is required.' }
$haveHelpers = (Test-Path tools\VRCast.AudioCapture.exe) -and (Test-Path tools\VRCast.WindowCapture.exe)
$buildHelpers = -not ($SkipHelpers -and $haveHelpers)
if ($buildHelpers -and -not (Get-Command cargo -ErrorAction SilentlyContinue)) { throw 'cargo (Rust) not found - needed for the window-capture helper. https://rustup.rs' }

Step 'Version'
$version = (Get-Content package.json -Raw | ConvertFrom-Json).version
Write-Host "package.json: $version"
Run 'version check' { node tools/bump-version.mjs --check }

Step 'plink (embedded into the installer)'
if (-not (Test-Path tools\plink.exe)) {
  [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
  Invoke-WebRequest -Uri 'https://the.earth.li/~sgtatham/putty/latest/w64/plink.exe' -OutFile tools\plink.exe -UseBasicParsing
}
Write-Host ('tools\plink.exe {0:N1} MB' -f ((Get-Item tools\plink.exe).Length / 1MB))

if ($buildHelpers) {
  Step 'Audio helper (.NET)'
  Run 'audio-helper' { dotnet publish audio-helper/VRCast.AudioCapture.csproj -c Release -o audio-helper/bin/publish }
  Copy-Item audio-helper\bin\publish\VRCast.AudioCapture.exe tools\ -Force

  Step 'Window-capture helper (Rust)'
  Run 'capture-helper' { cargo build --release --manifest-path capture-helper/Cargo.toml }
  Copy-Item capture-helper\target\release\vrcast-window-capture.exe tools\VRCast.WindowCapture.exe -Force
}
if ($Sign) { Run 'signing helpers' { powershell -ExecutionPolicy Bypass -File tools/sign.ps1 -TargetSet Helpers } }

Step 'Launcher (installer)'
Run 'launcher' { dotnet publish launcher/VRCastBridge.Launcher.csproj -c Release -o launcher/bin/publish }
if ($Sign) { Run 'signing' { powershell -ExecutionPolicy Bypass -File tools/sign.ps1 -TargetSet Launcher } }

Step 'dist\staging'
$staging = Join-Path $root 'dist\staging'
New-Item -ItemType Directory -Force $staging | Out-Null
$built = Join-Path $root 'launcher\bin\publish\VRCast Bridge.exe'
$result = Join-Path $staging 'VRCast Bridge.exe'
Copy-Item $built $result -Force
$file = Get-Item $result
$sha = (Get-FileHash $result -Algorithm SHA256).Hash
Write-Host ('{0}  {1:N1} MB  version {2}' -f $file.FullName, ($file.Length / 1MB), $version)
Write-Host "SHA256 $sha"
Write-Host 'Done. The file is only in dist\staging - the repository root and installed copies are untouched.'
