$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$env:POWERSHELL = $true

if (!(Get-Command sqlx -ErrorAction SilentlyContinue) -or (sqlx --version) -notlike "sqlx-cli 0.7.2") {
    Write-Output "sqlx-cli not found or not the required version, installing version 0.7.2..."
    cargo install sqlx-cli --version 0.7.2
}
