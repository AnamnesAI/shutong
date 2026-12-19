# Keep network responses, paths, and diagnostic output out of the shareable summary.
$ErrorActionPreference = 'Stop'
$summary = Join-Path $PSScriptRoot 'check-result.log'
$run = Join-Path $PSScriptRoot ([Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $run | Out-Null
$env:ST_HOME = Join-Path $run 'home'
New-Item -ItemType Directory -Path $env:ST_HOME | Out-Null
$env:ST_AUTH_MIRROR = '0'
$env:ST_VAULT = '0'
$env:ST_KERNEL_BIND = '127.0.0.1'
$env:ST_KERNEL_DB = Join-Path $env:ST_HOME 'kernel.db'
$env:ST_SHUTONG_TOKEN = $null
$env:ST_EVAL_FILE = $null
$checks = [ordered]@{ service = $false; doctor = $false; 'tests-lib' = $false; 'tests-cli' = $false; 'tests-mcp' = $false }
$server = $null
Set-Content -LiteralPath $summary -Value 'Running' -Encoding ASCII
try {
    $listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
    $listener.Start()
    $env:ST_KERNEL_PORT = [string]$listener.LocalEndpoint.Port
    $listener.Stop()
    $env:ST_CLI_BASE = "http://127.0.0.1:$env:ST_KERNEL_PORT"
    $server = Start-Process -FilePath (Join-Path $PSScriptRoot 'st-kernel.exe') -ArgumentList 'serve' -PassThru -NoNewWindow -RedirectStandardOutput "$run\kernel.out" -RedirectStandardError "$run\kernel.err"
    for ($i = 0; $i -lt 15; $i++) {
        Start-Sleep -Seconds 1
        if ($server.HasExited) { break }
        try {
            $null = Invoke-RestMethod "$env:ST_CLI_BASE/api/auth/status" -TimeoutSec 2 -MaximumRedirection 0
            $owner = Get-NetTCPConnection -LocalPort $env:ST_KERNEL_PORT -State Listen -OwningProcess $server.Id
            if ($owner -and !$server.HasExited) { $checks.service = $true; break }
        } catch { continue }
    }
    if ($checks.service) {
        $rng = [Security.Cryptography.RandomNumberGenerator]::Create()
        $bytes = New-Object byte[] 32
        try { $rng.GetBytes($bytes) } finally { $rng.Dispose() }
        $body = @{ username = 'wincheck'; password = [Convert]::ToBase64String($bytes) } | ConvertTo-Json -Compress
        $result = Invoke-RestMethod "$env:ST_CLI_BASE/api/auth/init" -Method Post -ContentType 'application/json' -Body $body -TimeoutSec 10 -MaximumRedirection 0
        if (!$result.ok) { throw 'Initialization failed' }
        $body = $result = $bytes = $null
        & "$PSScriptRoot\st-cli.exe" doctor *> "$run\doctor.out"
        $checks.doctor = $LASTEXITCODE -in 0,1
    }
    foreach ($suite in 'tests-lib','tests-cli','tests-mcp') {
        & "$PSScriptRoot\$suite.exe" *> "$run\$suite.out"
        $checks[$suite] = $LASTEXITCODE -eq 0
    }
} catch {
    Write-Warning 'Self-check interrupted. Do not share local diagnostic files.'
} finally {
    if ($server -and !$server.HasExited) { $server.Kill(); $server.WaitForExit() }
    $passed = @($checks.Values | Where-Object { $_ }).Count
    $failed = $checks.Count - $passed
    $lines = foreach ($item in $checks.GetEnumerator()) { "$($item.Key)=$($item.Value)" }
    $lines += "===RESULT=== PASS=$passed FAIL=$failed"
    Set-Content -LiteralPath $summary -Value $lines -Encoding ASCII
    $lines
}
exit $failed
