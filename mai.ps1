param(
    [ValidateSet('start','check','init-memory','test')][string]$Action = 'start',
    [switch]$ExternalLlama
)
$ErrorActionPreference = 'Stop'
$manifest = Join-Path $PSScriptRoot 'rust/Cargo.toml'
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) { throw 'Rust cargo가 필요합니다.' }
if ($Action -eq 'test') { & cargo test --workspace --locked --manifest-path $manifest; exit $LASTEXITCODE }
if ($Action -eq 'start') {
    & cargo build --release --locked --manifest-path $manifest -p mai-web --bins
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}
$arguments = @('run','--release','--locked','--manifest-path',$manifest,'-p','mai-web','--','--root',$PSScriptRoot)
if ($Action -eq 'init-memory') { $arguments += '--init-memory' }
elseif ($Action -eq 'check') { $arguments += '--check' }
elseif (-not $ExternalLlama) { $arguments += '--manage-llama' }
& cargo @arguments
exit $LASTEXITCODE
