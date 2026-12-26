# Signs VRCast Bridge binaries with the project's own certificate.
# Requires the existing project certificate and private key in the user's personal store.
# Run after building:  powershell -ExecutionPolicy Bypass -File tools/sign.ps1
param([ValidateSet('Existing', 'Helpers', 'Launcher')][string]$TargetSet = 'Existing')
$ErrorActionPreference = 'Stop'
$helpers = @('tools/VRCast.AudioCapture.exe', 'tools/VRCast.WindowCapture.exe')
$launcher = 'launcher/bin/publish/VRCast Bridge.exe'
$targets = switch ($TargetSet) {
  'Helpers' { $helpers }
  'Launcher' { $launcher }
  'Existing' { (@($launcher) + $helpers) | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } }
}
if (-not $targets) { throw 'No binaries to sign.' }
foreach ($file in $targets) {
  if (-not (Test-Path -LiteralPath $file -PathType Leaf)) { throw "Missing signing target: $file" }
}
# Exact DER match. A new self-signed certificate with the same subject would
# be rejected by existing installations. Never rotate the key during a build.
$publicFile = Join-Path $PSScriptRoot '..\launcher\assets\vrcast-code-signing.cer'
$publisher = [Convert]::ToBase64String([IO.File]::ReadAllBytes($publicFile))
$now = Get-Date
$cert = Get-ChildItem Cert:/CurrentUser/My -CodeSigningCert |
  Where-Object { $_.HasPrivateKey -and $_.NotBefore -le $now -and $_.NotAfter -gt $now -and
    [Convert]::ToBase64String($_.RawData) -ceq $publisher } |
  Select-Object -First 1

if (-not $cert) {
  throw 'No valid signing certificate with private key matching launcher/assets/vrcast-code-signing.cer in CurrentUser/My.'
}

foreach ($file in $targets) {
  $result = $null
  try {
    # A timestamp keeps the signature valid after the certificate expires.
    $result = Set-AuthenticodeSignature -FilePath $file -Certificate $cert `
      -HashAlgorithm SHA256 -TimestampServer 'http://timestamp.digicert.com' -ErrorAction Stop
  } catch {
    try { $result = Set-AuthenticodeSignature -FilePath $file -Certificate $cert -HashAlgorithm SHA256 -ErrorAction Stop }
    catch { throw "Cannot sign $file - $($_.Exception.Message)" }
  }
  # A self-signed certificate always reports UnknownError until it is trusted,
  # so report whether the signature landed on the file, not the chain verdict.
  $check = Get-AuthenticodeSignature $file
  if (-not $check.SignerCertificate -or [Convert]::ToBase64String($check.SignerCertificate.RawData) -cne $publisher -or
      $check.Status -notin @('Valid', 'NotTrusted', 'UnknownError')) {
    throw "Signature verification failed for $file ($($check.Status))"
  }
  '{0,-42} signed' -f $file
}

Write-Host ''
Write-Host 'To make Windows show the publisher name instead of "Unknown publisher",'
Write-Host 'install the exported certificate once (no admin rights needed):'
Write-Host '  Import-Certificate -FilePath launcher/assets/vrcast-code-signing.cer -CertStoreLocation Cert:/CurrentUser/Root'
