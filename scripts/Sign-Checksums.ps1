#Requires -Version 7.0
param(
    [Parameter(Mandatory)][string]$ChecksumPath,
    [Parameter(Mandatory)][string]$SigningKeyPath,
    [string]$OutputPath
)
$ErrorActionPreference = 'Stop'
$file = Get-Item -LiteralPath $ChecksumPath
if ($file.PSIsContainer -or $file.Length -lt 1 -or $file.Length -gt 1048576) { throw 'Checksum list must be a nonempty file of at most 1 MiB.' }
$root = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$private = [IO.Path]::GetFullPath($SigningKeyPath)
if (-not $OutputPath) { $OutputPath = $file.FullName + '.sig' }
$output = [IO.Path]::GetFullPath($OutputPath)
if ($private.StartsWith($root + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase)) { throw 'Keep the private key outside the source repository.' }
foreach ($protected in @($private, $file.FullName, (Join-Path $root 'assets/UpdatePublicKey.pem'), (Join-Path $root 'assets/UpdatePublicKey.der'))) {
    if ($output.Equals($protected, [StringComparison]::OrdinalIgnoreCase)) { throw 'Signature output must not overwrite the checksum list or a signing key.' }
}
$key = [Security.Cryptography.RSA]::Create()
$public = [Security.Cryptography.RSA]::Create()
try {
    $key.ImportFromPem([IO.File]::ReadAllText($private))
    $public.ImportFromPem([IO.File]::ReadAllText((Join-Path $root 'assets/UpdatePublicKey.pem')))
    $expected = [Convert]::ToBase64String([IO.File]::ReadAllBytes((Join-Path $root 'assets/UpdatePublicKey.der')))
    if ([Convert]::ToBase64String($key.ExportRSAPublicKey()) -ne $expected -or [Convert]::ToBase64String($public.ExportRSAPublicKey()) -ne $expected) { throw 'Signing key and both pinned public keys must match.' }
    $bytes = [IO.File]::ReadAllBytes($file.FullName)
    $signature = $key.SignData($bytes, [Security.Cryptography.HashAlgorithmName]::SHA256, [Security.Cryptography.RSASignaturePadding]::Pss)
    if (-not $public.VerifyData($bytes, $signature, [Security.Cryptography.HashAlgorithmName]::SHA256, [Security.Cryptography.RSASignaturePadding]::Pss)) { throw 'Checksum signature self-check failed.' }
    New-Item -ItemType Directory -Path (Split-Path -Parent $output) -Force | Out-Null
    [IO.File]::WriteAllBytes($output, $signature)
    Write-Output "Signed checksums: $output"
} finally { $key.Dispose(); $public.Dispose() }
