param(
    [Parameter(Mandatory = $true)][string]$Target,
    [Parameter(Mandatory = $true)][string]$Version
)
$ErrorActionPreference = "Stop"
$Version = $Version -replace "^v", ""
$root = Resolve-Path (Join-Path $PSScriptRoot "..")
$bin = Join-Path $root "target/$Target/release/whatsapp-mcp.exe"
if (-not (Test-Path $bin)) {
    throw "missing $bin"
}

$stage = Join-Path ([System.IO.Path]::GetTempPath()) ("whatsapp-mcp-stage-" + [guid]::NewGuid().ToString("n"))
New-Item -ItemType Directory -Path $stage | Out-Null
Copy-Item $bin (Join-Path $stage "whatsapp-mcp.exe")
$readme = Join-Path $root "README.md"
if (-not (Test-Path $readme)) {
    $readme = Join-Path $root "crates/whatsapp-mcp/README.md"
}
Copy-Item $readme (Join-Path $stage "README.md")
Copy-Item (Join-Path $root "LICENSE") (Join-Path $stage "LICENSE")

$out = Join-Path $root "dist"
New-Item -ItemType Directory -Force -Path $out | Out-Null
$name = "whatsapp-mcp-$Version-$Target.zip"
$zip = Join-Path $out $name
if (Test-Path $zip) {
    Remove-Item $zip
}
Push-Location $stage
try {
    Compress-Archive -Path "whatsapp-mcp.exe", "README.md", "LICENSE" -DestinationPath $zip
} finally {
    Pop-Location
}
$hash = (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLower()
[System.IO.File]::WriteAllText("$zip.sha256", "$hash  $name`n")
Copy-Item (Join-Path $stage "whatsapp-mcp.exe") (Join-Path $out "whatsapp-mcp.exe")
Remove-Item -Recurse -Force $stage
