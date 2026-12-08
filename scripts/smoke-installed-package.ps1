param(
    [Parameter(Mandatory = $true)]
    [string] $Binary
)

$ErrorActionPreference = "Stop"
$Binary = (Resolve-Path -LiteralPath $Binary).Path
$root = Join-Path $env:RUNNER_TEMP ("qwark-install-smoke-" + [guid]::NewGuid())
$homeDir = Join-Path $root "home"
$data = Join-Path $root "data"
$work = Join-Path $root "work"
$components = Join-Path $work "components"
$stdout = Join-Path $root "core.stdout.log"
$stderr = Join-Path $root "core.stderr.log"
$cookieJar = New-Object Microsoft.PowerShell.Commands.WebRequestSession
$password = "Qwark-Smoke-" + [guid]::NewGuid().ToString("N")
$listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
$listener.Start()
$port = $listener.LocalEndpoint.Port
$listener.Stop()
$base = "http://127.0.0.1:$port"

$oldLocalAppData = $env:LOCALAPPDATA
$oldComponents = $env:QWARK_COMPONENTS_DIR
$oldPort = $env:QWARK_API_PORT
$process = $null

function Start-Core {
    $script:process = Start-Process -FilePath $Binary -PassThru -WorkingDirectory $work -RedirectStandardOutput $stdout -RedirectStandardError $stderr
    for ($i = 0; $i -lt 60; $i++) {
        if ($script:process.HasExited) {
            $details = if (Test-Path $stderr) { Get-Content $stderr -Raw } else { "" }
            throw "Qwark exited before becoming ready. $details"
        }
        try {
            $null = Invoke-RestMethod -Uri "$base/healthz" -TimeoutSec 3
            return
        } catch {
            Start-Sleep -Seconds 1
        }
    }
    $details = if (Test-Path $stderr) { Get-Content $stderr -Raw } else { "" }
    throw "Qwark did not become ready within 60 seconds. $details"
}

function Stop-Core {
    if ($script:process -and -not $script:process.HasExited) {
        Stop-Process -Id $script:process.Id
        $script:process.WaitForExit()
    }
    $script:process = $null
}

try {
    New-Item -ItemType Directory -Force -Path $homeDir, $data, $components | Out-Null
    $env:LOCALAPPDATA = $data
    $env:QWARK_COMPONENTS_DIR = $components
    $env:QWARK_API_PORT = "$port"

    Start-Core

    $signinPage = Invoke-WebRequest -Uri "$base/signin"
    if ($signinPage.Content -notmatch 'auth-bootstrap-token') { throw "Sign-in page is missing first-run setup UI" }
    $signinScript = Invoke-WebRequest -Uri "$base/pages-assets/js/signin.js"
    if ($signinScript.Content -notmatch 'bootstrap_token') { throw "Sign-in JavaScript is missing bootstrap-token handling" }

    $startupOutput = Get-Content -LiteralPath $stdout -Raw
    $tokenMatch = [regex]::Match($startupOutput, 'Qwark first-run setup token[^\r\n]*:\s*([0-9a-f]{64})')
    if (-not $tokenMatch.Success) { throw "First-run setup token was not found in Core startup output" }
    $bootstrapToken = $tokenMatch.Groups[1].Value

    $status = Invoke-RestMethod -Uri "$base/v1/auth/status" -WebSession $cookieJar
    if (-not $status.setup_required) { throw "Fresh installation did not require owner setup" }

    $payload = @{ username = "beta-smoke"; display_name = "Beta Smoke"; password = $password; bootstrap_token = $bootstrapToken } | ConvertTo-Json -Compress
    $registered = Invoke-RestMethod -Method Post -Uri "$base/v1/auth/register" -ContentType "application/json" -Body $payload -WebSession $cookieJar
    if ($registered.username -ne "beta-smoke") { throw "Owner registration returned an unexpected identity" }

    $identity = Invoke-RestMethod -Uri "$base/v1/auth/me" -WebSession $cookieJar
    if ($identity.username -ne "beta-smoke") { throw "Registered session was not authenticated" }

    Stop-Core
    Start-Core

    $status = Invoke-RestMethod -Uri "$base/v1/auth/status" -WebSession $cookieJar
    if ($status.setup_required) { throw "Owner setup was unexpectedly reset after restart" }

    $identity = Invoke-RestMethod -Uri "$base/v1/auth/me" -WebSession $cookieJar
    if ($identity.username -ne "beta-smoke") { throw "Session did not survive the Core restart" }

    $login = Invoke-RestMethod -Method Post -Uri "$base/v1/auth/login" -ContentType "application/json" -Body $payload -WebSession $cookieJar
    if ($login.username -ne "beta-smoke") { throw "Owner login failed after restart" }

    Write-Output "Installed-package smoke test passed: first-run setup, owner registration, session persistence, restart and login."
}
finally {
    Stop-Core
    $env:LOCALAPPDATA = $oldLocalAppData
    $env:QWARK_COMPONENTS_DIR = $oldComponents
    $env:QWARK_API_PORT = $oldPort
    if (Test-Path $root) { Remove-Item -Recurse -Force $root }
}
