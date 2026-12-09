param([Parameter(Mandatory=$true)][string]$Server,[Parameter(Mandatory=$true)][string]$Session,[Parameter(Mandatory=$true)][string]$Key)
$ErrorActionPreference='Stop'
if (([Uri]$Server).Scheme -ne 'https') { throw 'HTTPS server required' }
$folder=Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid().ToString())
New-Item -ItemType Directory -Path $folder | Out-Null
try {
    $binary=Join-Path $folder 'mai-worker.exe'
    Invoke-WebRequest -UseBasicParsing -Uri "$Server/remote/agent/$Session/binary/windows" -Headers @{'X-MAI-Agent-Secret'=$Key} -OutFile $binary
    $env:MAI_REMOTE_SERVER=$Server; $env:MAI_REMOTE_SESSION=$Session; $env:MAI_REMOTE_KEY=$Key
    if (-not $env:MAI_CLIENT_WORKSPACE_ROOT) { $env:MAI_CLIENT_WORKSPACE_ROOT=(Get-Location).Path }
    & $binary
    if ($LASTEXITCODE -ne 0) { throw "Native worker exited with code $LASTEXITCODE" }
} finally { Remove-Item -LiteralPath $folder -Recurse -Force }
