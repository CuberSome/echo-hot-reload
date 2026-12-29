param(
    [string]$Jar = '',
    [string]$OutputDir = ''
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$repo = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($Jar)) { $Jar = Join-Path $repo 'release\echo-agent-0.11.1.jar' }
$jarPath = (Resolve-Path -LiteralPath $Jar).Path
$jarSlash = $jarPath -replace '\\', '/'
if ([string]::IsNullOrWhiteSpace($OutputDir)) { $OutputDir = Join-Path $repo 'target\refresh-only-jar' }
$work = [IO.Path]::GetFullPath($OutputDir)
if (Test-Path -LiteralPath $work) { Remove-Item -LiteralPath $work -Recurse -Force }
New-Item -ItemType Directory -Force -Path $work | Out-Null
$utf8 = New-Object Text.UTF8Encoding($false)
function Write-Utf8([string]$path, [string]$text) {
    $dir = Split-Path -Parent $path
    if ($dir -and !(Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    [IO.File]::WriteAllText($path, $text, $utf8)
}
function Waive-AtomicWrite([string]$path, [string]$text) {
    $tmp = "$path.tmp"
    Write-Utf8 $tmp $text
    [IO.File]::Move($tmp, $path, $true)
}
function Read-JsonFile([string]$path) {
    if (!(Test-Path -LiteralPath $path)) { return $null }
    try { return Get-Content -LiteralPath $path -Raw -ErrorAction Stop | ConvertFrom-Json } catch { return $null }
}
function Wait-Until([scriptblock]$predicate, [string]$what, [int]$timeoutMs = 15000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        $value = & $predicate
        if ($value) { return $value }
        Start-Sleep -Milliseconds 40
    }
    throw "Timed out waiting for $what"
}
function Quote-Arg([string]$value) {
    if ($value -match '[\s"]') { return '"' + ($value -replace '"', '\"') + '"' }
    return $value
}

$m2 = Join-Path $env:USERPROFILE '.m2\repository'
$mybatisJar = Join-Path $m2 'org\mybatis\mybatis\3.5.16\mybatis-3.5.16.jar'
if (!(Test-Path -LiteralPath $mybatisJar)) { throw "Missing offline dependency: $mybatisJar" }
$java = (Get-Command java -ErrorAction Stop).Source
$javac = (Get-Command javac -ErrorAction Stop).Source
$entries = @(& jar tf $jarPath 2>&1)
if ($entries -notcontains 'dev/echo/agent/EchoAgent.class') { throw "Agent jar missing EchoAgent.class: $jarPath" }

$jarSrc = Join-Path $work 'jar-src'
$jarFile = Join-Path $work 'temp-mappers.jar'
$localDir = Join-Path $work 'local'
$classes = Join-Path $work 'classes'
$runDir = Join-Path $work 'run'
New-Item -ItemType Directory -Force -Path $jarSrc, $localDir, $classes, $runDir | Out-Null
for ($i = 1; $i -le 17; $i++) {
    $xml = "<?xml version=`"1.0`" encoding=`"UTF-8`"?>`n<!DOCTYPE mapper PUBLIC `"-//mybatis.org//DTD Mapper 3.0//EN`" `"http://mybatis.org/dtd/mybatis-3-mapper.dtd`">`n<mapper namespace=`"benchjar.mapper.M$i`">`n  <select id=`"get`" resultType=`"java.lang.String`">SELECT 'JAR_M$i' AS RESULT</select>`n</mapper>`n"
    Write-Utf8 (Join-Path $jarSrc "mapper\M$i.xml") $xml
}
Push-Location $jarSrc
try {
    & jar cf $jarFile .
    if ($LASTEXITCODE -ne 0) { throw 'jar cf failed' }
} finally { Pop-Location }
$jarEntries = @(& jar tf $jarFile 2>&1 | Where-Object { $_ -match '\.xml$' })
if ($jarEntries.Count -ne 17) { throw "Expected 17 temp jar XML resources, got $($jarEntries.Count)" }

$localXml = Join-Path $localDir 'LocalMapper.xml'
function Write-LocalXml([string]$value, [string]$extra = '') {
    $text = "<?xml version=`"1.0`" encoding=`"UTF-8`"?>`n<!DOCTYPE mapper PUBLIC `"-//mybatis.org//DTD Mapper 3.0//EN`" `"http://mybatis.org/dtd/mybatis-3-mapper.dtd`">`n<mapper namespace=`"benchjar.local.LocalMapper`">$extra<select id=`"get`" resultType=`"java.lang.String`">SELECT '$value' AS RESULT</select></mapper>`n"
    Write-Utf8 $localXml $text
}
Write-LocalXml 'LOCAL_V1'

$fixtureRoot = Join-Path $repo 'tests\fixtures\mybatis'
$compile = & $javac -encoding UTF-8 -cp $mybatisJar -d $classes `
    (Join-Path $fixtureRoot 'org\springframework\context\support\LiveBeansView.java') `
    (Join-Path $fixtureRoot 'benchjar\RefreshOnlyJarApp.java') 2>&1
if ($LASTEXITCODE -ne 0) { throw "Fixture javac failed: $compile" }

$agentConfig = Join-Path $runDir 'agent.properties'
Write-Utf8 $agentConfig "mode=refresh-only`n"
$statusPath = Join-Path $runDir 'status.json'
$requestPath = Join-Path $runDir 'refresh-request.json'
$stateFile = Join-Path $runDir 'sql-state.txt'
$stopFile = Join-Path $runDir 'stop.flag'
$appOut = Join-Path $runDir 'app.out.log'
$appErr = Join-Path $runDir 'app.err.log'
$cp = "$classes;$mybatisJar"
$arguments = @(
    "-javaagent:$jarSlash=$($agentConfig -replace '\\', '/')",
    '-cp', $cp,
    'benchjar.RefreshOnlyJarApp', $jarFile, $localXml, $stateFile, $stopFile
)
$argLine = (($arguments | ForEach-Object { Quote-Arg $_ }) -join ' ')
$proc = Start-Process -FilePath $java -ArgumentList $argLine -WorkingDirectory $work -RedirectStandardOutput $appOut -RedirectStandardError $appErr -PassThru -WindowStyle Hidden
$seq = 0
try {
    $ready = Wait-Until {
        if (Test-Path -LiteralPath $appOut) {
            $text = [string](Get-Content -LiteralPath $appOut -Raw -ErrorAction SilentlyContinue)
            $m = [regex]::Match($text, 'APP_READY pid=(\d+)')
            if ($m.Success) { return $m.Groups[1].Value }
        }
        return $null
    } 'APP_READY' 30000
    if ([string]$ready -ne [string]$proc.Id) { throw "APP_READY pid=$ready differs from child $($proc.Id)" }
    $status = Wait-Until {
        $s = Read-JsonFile $statusPath
        if ($null -ne $s -and $s.state -eq 'ready' -and [string]$s.pid -eq [string]$ready) { return $s }
        return $null
    } 'Echo Agent ready' 15000
    $session = [string]$status.session
    if ([string]::IsNullOrWhiteSpace($session)) { throw 'Empty Agent session UUID' }
    $pidExpected = [string]$proc.Id

    function Invoke-Refresh([int]$seq) {
        $body = "{`"seq`":$seq,`"target`":`"$session`",`"session`":`"refresh-only-jar`",`"classes`":[`"benchjar.app.Probe`"],`"error`":null}"
        Waive-AtomicWrite $requestPath $body
        $receipt = Wait-Until {
            $s = Read-JsonFile $statusPath
            if ($null -ne $s -and [long]$s.request_seq -eq [long]$seq) { return $s }
            return $null
        } "refresh receipt seq=$seq" 15000
        if ([string]$receipt.pid -ne $pidExpected) { throw "seq=$seq PID changed: $($receipt.pid) != $pidExpected" }
        if ([bool]$receipt.pending_restart) { throw "seq=$seq unexpectedly set pending_restart: $($receipt.message)" }
        if ([string]$receipt.state -eq 'restart_required') { throw "seq=$seq unexpectedly requested restart: $($receipt.message)" }
        return $receipt
    }
    function Assert-StateSql([string[]]$mustHave) {
        Wait-Until {
            if (!(Test-Path -LiteralPath $stateFile)) { return $false }
            $text = Get-Content -LiteralPath $stateFile -Raw -ErrorAction SilentlyContinue
            if ($null -eq $text) { return $false }
            foreach ($needle in $mustHave) { if ($text -notmatch [regex]::Escape($needle)) { return $false } }
            return $true
        } "SQL state contains $($mustHave -join ', ')" 5000 | Out-Null
    }
    $jarNeedles = 1..17 | ForEach-Object { "JAR_M$_" }
    $first = Invoke-Refresh (++$seq)
    if ([string]$first.message -notmatch 'MyBatis XML: 1 reloaded, 0 failed, 17 skipped') {
        throw "First no-op refresh expected local baseline reload + 17 skipped jar resources: $($first.message)"
    }
    Assert-StateSql ($jarNeedles + @('LOCAL_V1'))
    for ($round = 2; $round -le 8; $round++) {
        $receipt = Invoke-Refresh (++$seq)
        if ([string]$receipt.state -ne 'refresh_skipped') { throw "No-op round $round expected refresh_skipped, got $($receipt.state): $($receipt.message)" }
        if ([string]$receipt.message -notmatch 'MyBatis XML: 0 reloaded, 0 failed, 17 skipped') {
            throw "No-op round $round expected 0 reloaded/17 skipped: $($receipt.message)"
        }
        Assert-StateSql ($jarNeedles + @('LOCAL_V1'))
    }
    Write-Output 'JAR17_NOOP_REPEAT_SAME_PID_NO_PENDING_OK'

    Write-LocalXml 'LOCAL_MIXED'
    $mixed = Invoke-Refresh (++$seq)
    if ([string]$mixed.state -ne 'refreshed') { throw "Mixed refresh expected refreshed, got $($mixed.state): $($mixed.message)" }
    if ([string]$mixed.message -notmatch 'MyBatis XML: 1 reloaded, 0 failed, 17 skipped') {
        throw "Mixed refresh expected 1 local reload + 17 skipped jar: $($mixed.message)"
    }
    Assert-StateSql ($jarNeedles + @('LOCAL_MIXED'))
    $mixedNoop = Invoke-Refresh (++$seq)
    if ([string]$mixedNoop.state -ne 'refresh_skipped' -or [string]$mixedNoop.message -notmatch 'MyBatis XML: 0 reloaded, 0 failed, 17 skipped') {
        throw "Mixed follow-up no-op failed: state=$($mixedNoop.state) message=$($mixedNoop.message)"
    }
    Assert-StateSql ($jarNeedles + @('LOCAL_MIXED'))
    Write-Output 'JAR17_MIXED_LOCAL_REFRESH_PRESERVES_LOADED_SQL_OK'

    Write-LocalXml 'LOCAL_COMPLEX' '<cache/>'
    $seq++
    Waive-AtomicWrite $requestPath "{`"seq`":$seq,`"target`":`"$session`",`"session`":`"refresh-only-jar`",`"classes`":[`"benchjar.app.Probe`"],`"error`":null}"
    $complex = Wait-Until {
        $s = Read-JsonFile $statusPath
        if ($null -ne $s -and [long]$s.request_seq -eq [long]$seq) { return $s }
        return $null
    } 'complex XML receipt' 15000
    if ([string]$complex.pid -ne $pidExpected) { throw 'Complex XML receipt changed PID' }
    if ([string]$complex.state -ne 'restart_required' -or -not [bool]$complex.pending_restart) {
        throw "Complex XML expected restart_required/pending_restart, got state=$($complex.state) pending=$($complex.pending_restart)"
    }
    if ([string]$complex.message -notmatch '1 restart required') { throw "Complex XML message missing restart required: $($complex.message)" }
    Assert-StateSql ($jarNeedles + @('LOCAL_MIXED'))
    if ($proc.HasExited) { throw 'Complex XML handling stopped the JVM process' }
    Write-Output 'JAR17_COMPLEX_XML_MANUAL_RESTART_PROMPT_OLD_SQL_KEPT_OK'
    Write-Output 'REFRESH_ONLY_JAR_PASS'
} finally {
    try { Write-Utf8 $stopFile 'stop' } catch { }
    if ($null -ne $proc -and !$proc.HasExited) {
        if (!$proc.WaitForExit(5000)) { try { $proc.Kill() } catch { } }
    }
}
