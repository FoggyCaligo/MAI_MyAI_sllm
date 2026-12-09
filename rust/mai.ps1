param(
    [ValidateSet('start','restart','update','stop','status','install','install-model','resolve-runtime','update-runtime','check','init-memory','test')][string]$Action='start',
    [switch]$ExternalLlama,
    [ValidateSet('ornith','gemma')][string]$Model='ornith'
)
$ErrorActionPreference='Stop'
$repoRoot=Split-Path -Parent $PSScriptRoot
$manifest=Join-Path $PSScriptRoot 'Cargo.toml'
$stage=$null
try {
    if ($Action -in @('restart','update','stop','status')) {
        $commandFile=Join-Path $repoRoot 'MAI_MEMORY/rust-manager.command'
        if (-not (Test-Path -LiteralPath $commandFile)) { throw 'Native manager가 실행 중이 아닙니다. start로 실행하세요.' }
        $active=[IO.File]::ReadAllText($commandFile,[Text.Encoding]::UTF8).TrimEnd([char[]]"`r`n")
        $stage=Join-Path ([IO.Path]::GetTempPath()) ('mai-control-'+[Guid]::NewGuid())
        New-Item -ItemType Directory -Path $stage | Out-Null
        $binary=Join-Path $stage 'mai-manager.exe'
        Copy-Item -LiteralPath $active -Destination $binary
        $options=@()
        if ($Action -eq 'update') { $Action='restart'; $options=@('--update') }
        & $binary $Action --root $repoRoot @options
        exit $LASTEXITCODE
    }
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) { throw 'Rust cargo가 필요합니다.' }
    if ($Action -in @('install','install-model','resolve-runtime','update-runtime')) { & cargo run --release --locked --manifest-path $manifest -p mai-web --bin mai-manager -- $Action --root $repoRoot --model $Model; exit $LASTEXITCODE }
    if ($Action -eq 'test') { & cargo test --workspace --locked --manifest-path $manifest; exit $LASTEXITCODE }
    if ($Action -in @('check','init-memory')) { & cargo run --release --locked --manifest-path $manifest -p mai-web --bin mai-web -- --root $repoRoot "--$Action"; exit $LASTEXITCODE }
    & cargo build --release --locked --manifest-path $manifest -p mai-web --bins
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $options=@(); $resume=@()
    if ($ExternalLlama) { $options=@('--external-llama') }
    while ($true) {
        $stage=Join-Path ([IO.Path]::GetTempPath()) ('mai-supervisor-'+[Guid]::NewGuid())
        New-Item -ItemType Directory -Path $stage | Out-Null
        & cargo run --quiet --release --locked --manifest-path $manifest -p mai-web --bin mai-manager -- stage --root $repoRoot --directory $stage
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        & (Join-Path $stage 'mai-manager.exe') supervise --root $repoRoot @options @resume
        $code=$LASTEXITCODE
        Remove-Item -LiteralPath $stage -Recurse -Force; $stage=$null
        if ($code -ne 75) { exit $code }
        $resume=@('--resume')
    }
} finally { if ($stage -and (Test-Path -LiteralPath $stage)) { Remove-Item -LiteralPath $stage -Recurse -Force } }
