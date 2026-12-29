param(
    [string]$Jar = ''
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($Jar)) { $Jar = Join-Path $repo 'target\verify-0.8.8\dist\echo-agent.jar' }
$jarPath = (Resolve-Path -LiteralPath $Jar).Path
$jarSlash = $jarPath -replace '\\', '/'
$base = Join-Path $repo 'target\debug-spring-jdi-0.8.8'
if (Test-Path -LiteralPath $base) { Remove-Item -LiteralPath $base -Recurse -Force }
New-Item -ItemType Directory -Force -Path $base | Out-Null
$utf8 = New-Object Text.UTF8Encoding($false)

function Write-Utf8([string]$path, [string]$text) {
    $dir = Split-Path -Parent $path
    if ($dir -and !(Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    [IO.File]::WriteAllText($path, $text, $utf8)
}

function Invoke-Logged([string]$file, [string[]]$arguments, [string]$out, [string]$err, [int]$timeoutMs = 120000) {
    $p = Start-Process -FilePath $file -ArgumentList $arguments -WorkingDirectory $base -RedirectStandardOutput $out -RedirectStandardError $err -PassThru -WindowStyle Hidden
    if (!$p.WaitForExit($timeoutMs)) {
        try { $p.Kill() } catch { }
        throw "Timed out: $file $($arguments -join ' ')"
    }
}

function Read-JsonFile([string]$path) {
    if (!(Test-Path -LiteralPath $path)) { return $null }
    try { return Get-Content -LiteralPath $path -Raw | ConvertFrom-Json } catch { return $null }
}

function Wait-FileText([string]$path, [string]$pattern, [string]$what, [int]$timeoutMs = 15000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (Test-Path -LiteralPath $path) {
            try {
                $text = Get-Content -LiteralPath $path -Raw
                if ($text -match $pattern) { return $Matches }
            } catch { }
        }
        Start-Sleep -Milliseconds 50
    }
    throw "Timed out waiting for $what in $path"
}

function Wait-Status([string]$path, [scriptblock]$predicate, [string]$what, [int]$timeoutMs = 15000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        $s = Read-JsonFile $path
        if ($s -ne $null -and (& $predicate $s)) { return $s }
        Start-Sleep -Milliseconds 50
    }
    $content = if (Test-Path -LiteralPath $path) { Get-Content -LiteralPath $path -Raw } else { '<missing>' }
    throw "Timed out waiting for $what. Status: $content"
}

function Write-Request([string]$path, [string]$json) {
    $tmp = "$path.tmp"
    [IO.File]::WriteAllText($tmp, $json, $utf8)
    if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path -Force }
    Move-Item -LiteralPath $tmp -Destination $path
}

$m2 = Join-Path $env:USERPROFILE '.m2\repository'
$jars = @(
    (Join-Path $m2 'org\springframework\boot\spring-boot\2.7.18\spring-boot-2.7.18.jar'),
    (Join-Path $m2 'org\springframework\boot\spring-boot-autoconfigure\2.7.18\spring-boot-autoconfigure-2.7.18.jar'),
    (Join-Path $m2 'org\springframework\spring-core\5.3.31\spring-core-5.3.31.jar'),
    (Join-Path $m2 'org\springframework\spring-context\5.3.31\spring-context-5.3.31.jar'),
    (Join-Path $m2 'org\springframework\spring-beans\5.3.31\spring-beans-5.3.31.jar'),
    (Join-Path $m2 'org\springframework\spring-aop\5.3.31\spring-aop-5.3.31.jar'),
    (Join-Path $m2 'org\springframework\spring-expression\5.3.31\spring-expression-5.3.31.jar'),
    (Join-Path $m2 'org\springframework\spring-jcl\5.3.31\spring-jcl-5.3.31.jar'),
    (Join-Path $m2 'org\yaml\snakeyaml\1.30\snakeyaml-1.30.jar'),
    (Join-Path $m2 'org\springframework\cloud\spring-cloud-context\3.1.8\spring-cloud-context-3.1.8.jar'),
    (Join-Path $m2 'org\springframework\cloud\spring-cloud-commons\3.1.8\spring-cloud-commons-3.1.8.jar')
)
foreach ($j in $jars) {
    if (!(Test-Path -LiteralPath $j)) { throw "Missing offline Spring Boot dependency: $j" }
}
$cp = $jars -join ';'

$java = (Get-Command java).Source
$javac = (Get-Command javac).Source
Invoke-Logged $java @('-version') (Join-Path $base 'java-version.out') (Join-Path $base 'java-version.err')
$versionText = (Get-Content -LiteralPath (Join-Path $base 'java-version.err') -Raw)
if ($versionText -notmatch '"17') { throw "JDK 17 required, got: $versionText" }
Write-Output ("JDK17_OK " + ($versionText -replace '\r?\n', ' ').Trim())

$fixtureDir = Join-Path $PSScriptRoot 'fixtures\debug'
$template = Get-Content -LiteralPath (Join-Path $fixtureDir 'DebugTarget.java.template') -Raw
$srcV1 = Join-Path $base 'src-v1\echodebug\DebugTarget.java'
$srcV2 = Join-Path $base 'src-v2\echodebug\DebugTarget.java'
Write-Utf8 $srcV1 ($template -replace '__VALUE__', '1')
Write-Utf8 $srcV2 ($template -replace '__VALUE__', '2')
$appSrc = Join-Path $base 'src-v1\echodebug\EchoDebugApp.java'
Copy-Item -LiteralPath (Join-Path $fixtureDir 'echodebug\EchoDebugApp.java') -Destination $appSrc -Force
$classesV1 = Join-Path $base 'classes-v1'
$classesV2 = Join-Path $base 'classes-v2'
$driverClasses = Join-Path $base 'driver-classes'
New-Item -ItemType Directory -Force -Path $classesV1, $classesV2, $driverClasses | Out-Null
Invoke-Logged $javac @('-g', '-encoding', 'UTF-8', '-cp', $cp, '-d', $classesV1, $srcV1, $appSrc) (Join-Path $base 'javac-v1.out') (Join-Path $base 'javac-v1.err')
Invoke-Logged $javac @('-g', '-encoding', 'UTF-8', '-d', $classesV2, $srcV2) (Join-Path $base 'javac-v2.out') (Join-Path $base 'javac-v2.err')
Invoke-Logged $javac @('--add-modules', 'jdk.jdi', '-encoding', 'UTF-8', '-d', $driverClasses, (Join-Path $fixtureDir 'echodebug\JdiDriver.java')) (Join-Path $base 'javac-driver.out') (Join-Path $base 'javac-driver.err')
$compiledFiles = @(
    (Join-Path $classesV1 'echodebug\EchoDebugApp.class'),
    (Join-Path $classesV1 'echodebug\DebugTarget.class'),
    (Join-Path $classesV2 'echodebug\DebugTarget.class'),
    (Join-Path $driverClasses 'echodebug\JdiDriver.class')
)
foreach ($compiled in $compiledFiles) {
    if (!(Test-Path -LiteralPath $compiled)) {
        $details = @('javac-v1.err', 'javac-v2.err', 'javac-driver.err') | ForEach-Object {
            $p = Join-Path $base $_
            if (Test-Path -LiteralPath $p) { Get-Content -LiteralPath $p -Raw } else { '' }
        }
        throw "Fixture compilation failed; missing $compiled`n$($details -join "`n")"
    }
}
Write-Output 'FIXTURES_COMPILED Boot=2.7.18'

$runDir = Join-Path $base 'run'
New-Item -ItemType Directory -Force -Path $runDir | Out-Null
$config = Join-Path $runDir 'agent.properties'
Write-Utf8 $config "mode=refresh-only`n"
$configSlash = $config -replace '\\', '/'
$statusPath = Join-Path $runDir 'status.json'
$requestPath = Join-Path $runDir 'refresh-request.json'
$stopPath = Join-Path $runDir 'stop.flag'
$appOut = Join-Path $runDir 'app.out.log'
$appErr = Join-Path $runDir 'app.err.log'
$driverOut = Join-Path $runDir 'driver.out.log'
$driverErr = Join-Path $runDir 'driver.err.log'
$v2Class = Join-Path $classesV2 'echodebug\DebugTarget.class'

$javaArgs = @(
    '-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:0',
    "-javaagent:$jarSlash=$configSlash",
    '-cp', "$classesV1;$cp",
    'echodebug.EchoDebugApp', $stopPath
)
$appProc = $null
$driverProc = $null
try {
    $appProc = Start-Process -FilePath $java -ArgumentList $javaArgs -WorkingDirectory $runDir -RedirectStandardOutput $appOut -RedirectStandardError $appErr -PassThru -WindowStyle Hidden
    $listenMatch = Wait-FileText $appOut 'Listening for transport dt_socket at address: (\d+)' 'JDWP listening port' 20000
    $port = $listenMatch[1]
    Write-Output "JDWP_LISTENING address=127.0.0.1:$port pid=$($appProc.Id)"
    $driverArgs = @(
        '--add-modules', 'jdk.jdi',
        '-cp', $driverClasses,
        'echodebug.JdiDriver', $port, $v2Class, $appOut, '5', $runDir
    )
    $driverProc = Start-Process -FilePath $java -ArgumentList $driverArgs -WorkingDirectory $runDir -RedirectStandardOutput $driverOut -RedirectStandardError $driverErr -PassThru -WindowStyle Hidden
    $jdiReady = Join-Path $runDir 'jdi-ready.flag'
    $deadline = [DateTime]::UtcNow.AddMilliseconds(45000)
    while (!(Test-Path -LiteralPath $jdiReady)) {
        if ($driverProc.HasExited) {
            $dout = if (Test-Path -LiteralPath $driverOut) { Get-Content -LiteralPath $driverOut -Raw } else { '' }
            $derr = if (Test-Path -LiteralPath $driverErr) { Get-Content -LiteralPath $driverErr -Raw } else { '' }
            throw "JDI driver exited before pass. stdout=$dout stderr=$derr"
        }
        if ([DateTime]::UtcNow -gt $deadline) { throw 'Timed out waiting for JDI driver pass' }
        Start-Sleep -Milliseconds 100
    }
    $driverText = Get-Content -LiteralPath $driverOut -Raw
    Write-Output $driverText.Trim()
    if ($driverText -notmatch 'HIT1 value=1') { throw "First breakpoint did not see value 1: $driverText" }
    if ($driverText -notmatch 'REDEFINE_OK') { throw "JDI redefine did not succeed: $driverText" }
    if ($driverText -notmatch 'RESET_BREAKPOINT_HIT=true value=2') { throw "Reset breakpoint did not see redefined value 2: $driverText" }
    if ($driverText -notmatch 'APP_VALUE_AFTER_REDEFINE=true') { throw "Application did not print redefined value 2: $driverText" }

    $ready = Wait-Status $statusPath { param($s) $s.state -eq 'ready' } 'agent ready' 15000
    if ([string]$ready.pid -ne [string]$appProc.Id) { throw "status pid $($ready.pid) != child pid $($appProc.Id)" }
    if ($ready.mode -ne 'refresh-only') { throw "unexpected agent mode: $($ready.mode)" }
    $session = $ready.session
    Write-Output "AGENT_READY mode=refresh-only pid=$($appProc.Id) session=$session"

    $request = "{`"seq`":10,`"target`":`"$session`",`"session`":`"jdi-debug-1`",`"classes`":[`"echodebug.DebugTarget`"],`"error`":null}"
    Write-Request $requestPath $request
    $receipt = Wait-Status $statusPath { param($s) $s.request_seq -eq 10 } 'spring refresh receipt' 15000
    if ($receipt.state -ne 'refreshed') { throw "Spring refresh did not succeed: $($receipt | ConvertTo-Json -Compress)" }
    if ($receipt.host_session -ne '') { throw "host_session should stay empty: $($receipt.host_session)" }
    if ($receipt.message -notmatch '^Spring refresh: 1 refreshed, 0 failed, 0 context\(s\) without refresh beans$') {
        throw "unexpected Spring refresh message: $($receipt.message)"
    }
    if ([string]$receipt.pid -ne [string]$appProc.Id -or $receipt.session -ne $session) {
        throw "Agent process/session changed after JDI redefine"
    }
    $eventMatch = Wait-FileText $appOut 'ENV_CHANGE_EVENT=(\d+)' 'Spring EnvironmentChangeEvent' 5000
    if ([int]$eventMatch[1] -lt 1) { throw "No EnvironmentChangeEvent observed" }
    if ((Get-Content -LiteralPath $appOut -Raw) -notmatch 'SPRING_READY beans=\d+ refresher=true refreshScope=true') {
        throw "Spring Boot RefreshScope/ContextRefresher not ready"
    }
    Write-Output "SPRING_REFRESH_OK state=$($receipt.state) message=$($receipt.message) env_events=$($eventMatch[1]) host_session=''"
    Write-Output "PID_SESSION_UNCHANGED=true pid=$($appProc.Id)"
    Write-Output 'DEBUG_JDI_SPRING_PASS'
}
finally {
    Write-Utf8 (Join-Path $runDir 'jdi-release.flag') "release`n"
    Write-Utf8 $stopPath "stop`n"
    if ($driverProc) {
        if (!$driverProc.WaitForExit(5000)) { try { $driverProc.Kill() } catch { } }
        Write-Output "DRIVER_EXITED=$($driverProc.HasExited) exit=$($driverProc.ExitCode)"
    }
    if ($appProc) {
        if (!$appProc.WaitForExit(6000)) { try { $appProc.Kill() } catch { } }
        Write-Output "APP_EXITED=$($appProc.HasExited) pid=$($appProc.Id)"
    }
    Write-Output '--- driver stderr ---'
    if (Test-Path -LiteralPath $driverErr) { Get-Content -LiteralPath $driverErr }
    Write-Output '--- app stderr tail ---'
    if (Test-Path -LiteralPath $appErr) { Get-Content -LiteralPath $appErr -Tail 30 }
}
