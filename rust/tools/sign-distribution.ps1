# Windows distribution only. Never use a developer's personal certificate store.
[CmdletBinding()]
param([Parameter(Mandatory)][ValidateSet('Helpers', 'Launcher')][string]$TargetSet)
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or
    $env:RUNNER_OS -ne 'Windows' -or $env:GITHUB_EVENT_NAME -ne 'push' -or
    $env:GITHUB_REPOSITORY -cne 'Kevanko/VRCast-Bridge' -or $env:GITHUB_ACTOR -ne 'Kevanko' -or
    $env:GITHUB_REF -cne 'refs/heads/codex/rust-gpui' -or !$env:SIGN_PFX -or !$env:SIGN_PFX_PASSWORD) {
    throw 'Signing is restricted to the protected release job on a hosted Windows runner.'
}
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).Path
$public = Join-Path $root 'launcher/assets/vrcast-code-signing.cer'
$pin = [Security.Cryptography.X509Certificates.X509Certificate2]::new($public)
$keyPath = "Cert:\CurrentUser\My\$($pin.Thumbprint)"
if (Test-Path -LiteralPath $keyPath) { throw 'Expected a clean hosted signing job.' }
$file = Join-Path $env:RUNNER_TEMP ([guid]::NewGuid().ToString('N') + '.pfx')
try {
    [IO.File]::WriteAllBytes($file, [Convert]::FromBase64String($env:SIGN_PFX))
    $password = ConvertTo-SecureString $env:SIGN_PFX_PASSWORD -AsPlainText -Force
    Remove-Item -LiteralPath Env:SIGN_PFX, Env:SIGN_PFX_PASSWORD
    Import-PfxCertificate -FilePath $file -CertStoreLocation Cert:\CurrentUser\My -Password $password | Out-Null
    Remove-Item -LiteralPath $file
    if (!(Test-Path -LiteralPath $keyPath)) { throw 'The signing certificate does not match the published issuer.' }
    Push-Location -LiteralPath (Join-Path $env:RUNNER_TEMP 'package')
    try {
        & (Join-Path $root 'tools/sign.ps1') -TargetSet $TargetSet
    } finally { Pop-Location }
} finally {
    if (Test-Path -LiteralPath $file) { Remove-Item -LiteralPath $file }
    if (Test-Path -LiteralPath $keyPath) { Remove-Item -LiteralPath $keyPath -DeleteKey }
    if ($password) { $password.Dispose() }
    $pin.Dispose()
}
