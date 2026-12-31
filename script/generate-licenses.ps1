#Requires -Version 7.3
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$CARGO_ABOUT_VERSION="0.8.2"
$outputFile=$args[0] ? $args[0] : "$(Get-Location)/assets/licenses.md"
$templateFile="script/licenses/template.md.hbs"

$needsInstall = $false
try {
    $versionOutput = cargo about --version
    if (-not ($versionOutput -match "cargo-about $CARGO_ABOUT_VERSION")) {
        $needsInstall = $true
    } else {
        Write-Host "cargo-about@$CARGO_ABOUT_VERSION is already installed"
    }
} catch {
    $needsInstall = $true
}

if ($needsInstall) {
    Write-Host "Installing cargo-about@$CARGO_ABOUT_VERSION..."
    cargo install "cargo-about@$CARGO_ABOUT_VERSION"
}

Write-Host "Generating cargo licenses"

$failFlag = $env:ALLOW_MISSING_LICENSES ? "" : "--fail"
$args = @('about', 'generate', $failFlag, '-c', 'script/licenses/zed-licenses.toml', $templateFile, '-o', $outputFile) | Where-Object { $_ }
cargo @args

Write-Host "Applying replacements"
$replacements = @{
    '&quot;' = '"'
    '&#x27;' = "'"
    '&#x3D;' = '='
    '&#x60;' = '`'
    '&lt;'   = '<'
    '&gt;'   = '>'
}
$content = Get-Content $outputFile
foreach ($find in $replacements.keys) {
    $content = $content -replace $find, $replacements[$find]
}
@(
    "# ###### THEME LICENSES ######`n"
    Get-Content assets/themes/LICENSES
    "`n# ###### ICON LICENSES ######`n"
    Get-Content assets/icons/LICENSES
    "`n# ###### CODE LICENSES ######`n"
    $content
    "`n## blink-code-16M`n"
    Get-Content crates/semble_core/assets/blink-code-16M/LICENSE
    "`n## quickjs-wasi`n"
    Get-Content crates/agent/vendor/quickjs-wasi/LICENSE -Encoding UTF8
    ""
    Get-Content crates/agent/vendor/quickjs-wasi/THIRD-PARTY-NOTICES.md -Encoding UTF8
) | Set-Content -Path $outputFile -Encoding UTF8

Write-Host "generate-licenses completed. See $outputFile"
