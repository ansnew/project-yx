# Install the LaMa ONNX model for AI Remove Object.
#
# This script is EXPLICIT and OFFLINE-FIRST by design: the editor never
# downloads models on its own, and no URL is hardcoded here. You supply the
# source, so you decide which publisher and licence you trust.
#
# Usage:
#   .\scripts\fetch-lama-model.ps1 -From "C:\Downloads\big-lama.onnx"
#   .\scripts\fetch-lama-model.ps1 -Url "https://<your-source>/lama.onnx"
#
# See models/README.md for details.

param(
    [string]$From = "",
    [string]$Url = "",
    [string]$Dest = ""
)

$ErrorActionPreference = "Stop"

if ([string]::IsNullOrWhiteSpace($Dest)) {
    $base = $env:LOCALAPPDATA
    if ([string]::IsNullOrWhiteSpace($base)) { $base = $env:HOME }
    if ([string]::IsNullOrWhiteSpace($base)) { $base = "." }
    $Dest = Join-Path $base "ProjectYX\models\lama\lama.onnx"
}

if ([string]::IsNullOrWhiteSpace($From) -and [string]::IsNullOrWhiteSpace($Url)) {
    Write-Host ""
    Write-Host "AI model not installed." -ForegroundColor Yellow
    Write-Host ""
    Write-Host "This script needs a source. Either:"
    Write-Host "  -From <path>   use a file you already downloaded"
    Write-Host "  -Url  <link>   download from a source you trust"
    Write-Host ""
    Write-Host "A URL is not hardcoded on purpose. See models/README.md."
    exit 1
}

$dir = Split-Path -Parent $Dest
New-Item -ItemType Directory -Force -Path $dir | Out-Null

$tmp = "$Dest.partial"
try {
    if (-not [string]::IsNullOrWhiteSpace($From)) {
        if (-not (Test-Path $From)) {
            Write-Host "Source not found: $From" -ForegroundColor Red
            exit 1
        }
        Write-Host "Copying from $From ..."
        Copy-Item -Path $From -Destination $tmp -Force
    }
    else {
        Write-Host "Downloading from $Url ..."
        Write-Host "(make sure this is a trusted publisher - see models/README.md)"
        Invoke-WebRequest -Uri $Url -OutFile $tmp -UseBasicParsing
    }

    # Validate before promoting: a saved HTML error page is a very common
    # mistake, and a partial file left at the real path would be worse than
    # no file at all.
    $len = (Get-Item $tmp).Length
    if ($len -lt 1MB) {
        Write-Host ""
        Write-Host "Rejected: only $len bytes." -ForegroundColor Red
        Write-Host "That is too small to be a model - you probably saved an"
        Write-Host "HTML error or consent page instead of the weights."
        Remove-Item $tmp -Force -ErrorAction SilentlyContinue
        exit 1
    }

    Move-Item -Path $tmp -Destination $Dest -Force
    Write-Host ""
    Write-Host "Installed: $Dest" -ForegroundColor Green
    Write-Host ("Size: {0:N1} MB" -f ($len / 1MB))
    Write-Host ""
    Write-Host "Optional integrity check:"
    Write-Host "  (Get-FileHash '$Dest' -Algorithm SHA256).Hash.ToLower() > '$dir\lama.sha256'"
}
catch {
    Write-Host "Failed: $_" -ForegroundColor Red
    Remove-Item $tmp -Force -ErrorAction SilentlyContinue
    exit 1
}
