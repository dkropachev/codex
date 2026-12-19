param(
    [Parameter(Mandatory)][uri]$Url,
    [Parameter(Mandatory)][string]$Sha256,
    [Parameter(Mandatory)][string]$Executable
)

$ErrorActionPreference = 'Stop'
$destination = Join-Path $env:RUNNER_TEMP ([IO.Path]::GetFileNameWithoutExtension($Executable))
$archive = "$destination.zip"
Invoke-WebRequest -Uri $Url -OutFile $archive -MaximumRetryCount 5 -RetryIntervalSec 5

if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $Sha256) {
    throw "SHA256 mismatch for $Url"
}

Expand-Archive -LiteralPath $archive -DestinationPath $destination -Force
if (-not (Test-Path -LiteralPath (Join-Path $destination $Executable) -PathType Leaf)) {
    throw "$Executable is missing from $Url"
}
Add-Content -LiteralPath $env:GITHUB_PATH -Value $destination -Encoding utf8
