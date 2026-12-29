param(
    [string]$Jar = '',
    [int]$Rounds = 3,
    [string]$OutputDir = '',
    [switch]$ReloadMode
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$repo = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
if ([string]::IsNullOrWhiteSpace($Jar)) { $Jar = Join-Path $repo 'release\echo-agent-0.11.1.jar' }
$jarPath = (Resolve-Path -LiteralPath $Jar).Path
$jarSlash = $jarPath -replace '\\', '/'
if ($Rounds -lt 2) { throw "Rounds must be >= 2, got $Rounds" }
if ([string]::IsNullOrWhiteSpace($OutputDir)) { $OutputDir = Join-Path $repo 'target\bench011' }
$outDir = [IO.Path]::GetFullPath($OutputDir)
$agentMode = if ($ReloadMode) { 'reload' } else { 'refresh-only' }
$work = Join-Path $outDir 'work'
if (Test-Path -LiteralPath $work) { Remove-Item -LiteralPath $work -Recurse -Force }
New-Item -ItemType Directory -Force -Path $work | Out-Null
$resultPath = Join-Path $outDir 'result.json'
$summaryPath = Join-Path $outDir 'summary.md'
$reportPath = Join-Path $outDir 'report.md'
$utf8 = New-Object Text.UTF8Encoding($false)

function Write-Utf8([string]$path, [string]$text) {
    $dir = Split-Path -Parent $path
    if ($dir -and !(Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    [IO.File]::WriteAllText($path, $text, $utf8)
}
function Write-AtomicUtf8([string]$path, [string]$text) {
    $dir = Split-Path -Parent $path
    if ($dir -and !(Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    $tmp = "$path.tmp"
    [IO.File]::WriteAllText($tmp, $text, $utf8)
    # 仅本脚本临时测试文件的原子替换：Windows 上外部读取者短暂占用目标时
    # Move 会报共享冲突；只对短暂共享/锁冲突做有限重试，最终仍原样抛出，绝不改为非原子覆盖。
    $maxAttempts = 20
    for ($attempt = 1; ; $attempt++) {
        try {
            [IO.File]::Move($tmp, $path, $true)
            return
        } catch {
            $ex = $_.Exception
            while ($ex -is [Management.Automation.MethodInvocationException] -and $null -ne $ex.InnerException) { $ex = $ex.InnerException }
            $win32Code = if ($ex.HResult) { $ex.HResult -band 0xFFFF } else { 0 }
            $isSharing = ($ex -is [IO.IOException]) -and (($win32Code -eq 32) -or ($win32Code -eq 33))
            if (!$isSharing -or $attempt -ge $maxAttempts) { throw }
            Start-Sleep -Milliseconds ([math]::Min(200, 10 * $attempt))
        }
    }
}
function Get-Sha256([string]$path) {
    $sha = [Security.Cryptography.SHA256]::Create()
    try { return ([BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($path)))).Replace('-', '').ToLowerInvariant() }
    finally { $sha.Dispose() }
}
function Read-JsonFile([string]$path) {
    if (!(Test-Path -LiteralPath $path)) { return $null }
    try { return Get-Content -LiteralPath $path -Raw -ErrorAction Stop | ConvertFrom-Json } catch { return $null }
}
function Wait-Status([string]$path, [scriptblock]$predicate, [string]$what, [int]$timeoutMs = 15000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        $s = Read-JsonFile $path
        if ($s -ne $null -and (& $predicate $s)) { return $s }
        Start-Sleep -Milliseconds 5
    }
    $content = if (Test-Path -LiteralPath $path) { Get-Content -LiteralPath $path -Raw } else { '<missing>' }
    throw "Timed out waiting for $what. Status: $content"
}
function Wait-FileRegex([string]$path, [string]$pattern, [string]$what, [int]$timeoutMs = 30000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (Test-Path -LiteralPath $path) {
            try {
                $text = Get-Content -LiteralPath $path -Raw -ErrorAction Stop
                if ($text -match $pattern) { return $Matches }
            } catch { }
        }
        Start-Sleep -Milliseconds 40
    }
    $content = if (Test-Path -LiteralPath $path) { Get-Content -LiteralPath $path -Raw } else { '<missing>' }
    throw "Timed out waiting for $what in $path. Content tail: $($content.Substring([math]::Max(0, $content.Length - 1200)))"
}
function Invoke-Captured([string]$file, [string[]]$arguments, [string]$outFile, [string]$errFile, [int]$timeoutMs = 120000) {
    foreach ($f in @($outFile, $errFile)) { if (Test-Path -LiteralPath $f) { Remove-Item -LiteralPath $f -Force } }
    $sw = [Diagnostics.Stopwatch]::StartNew()
    Push-Location -LiteralPath $work
    try {
        & $file @arguments 1> $outFile 2> $errFile
        $exitCode = $LASTEXITCODE
    }
    finally { Pop-Location }
    $sw.Stop()
    $stdout = ''
    $stderr = ''
    if (Test-Path -LiteralPath $outFile) {
        $tmpText = Get-Content -LiteralPath $outFile -Raw -ErrorAction SilentlyContinue
        if ($null -ne $tmpText) { $stdout = [string]$tmpText }
    }
    if (Test-Path -LiteralPath $errFile) {
        $tmpText = Get-Content -LiteralPath $errFile -Raw -ErrorAction SilentlyContinue
        if ($null -ne $tmpText) { $stderr = [string]$tmpText }
    }
    return [ordered]@{ exit = $exitCode; ms = $sw.Elapsed.TotalMilliseconds; out = $stdout; err = $stderr }
}
function Get-LogMatchCount([string]$path, [string]$pattern) {
    if (!(Test-Path -LiteralPath $path)) { return 0 }
    try {
        $text = Get-Content -LiteralPath $path -Raw -ErrorAction Stop
        return ([regex]::Matches($text, $pattern)).Count
    } catch { return 0 }
}
function Get-Stats($values) {
    $list = New-Object System.Collections.Generic.List[double]
    if ($null -ne $values) {
        foreach ($v in $values) {
            if ($null -ne $v) { $list.Add([double]$v) }
        }
    }
    if ($list.Count -eq 0) { return $null }
    $arr = $list.ToArray()
    [Array]::Sort($arr)
    $avg = ($arr | Measure-Object -Average).Average
    $p50 = $arr[[int][math]::Floor(($arr.Count - 1) * 0.50)]
    $p95 = $arr[[int][math]::Floor(($arr.Count - 1) * 0.95)]
    return [ordered]@{
        count = $arr.Count
        min_ms = [math]::Round($arr[0], 3)
        avg_ms = [math]::Round($avg, 3)
        p50_ms = [math]::Round($p50, 3)
        p95_ms = [math]::Round($p95, 3)
        max_ms = [math]::Round($arr[$arr.Count - 1], 3)
    }
}
function Get-Ms([long]$ns) { return [math]::Round($ns / 1000000.0, 3) }
function Quote-Arg([string]$value) {
    if ($value -match '[\s"]') { return '"' + ($value -replace '"', '\"') + '"' }
    return $value
}

# ---------------------------------------------------------------------------
# 离线依赖与 JDK17 检查
# ---------------------------------------------------------------------------
$m2 = Join-Path $env:USERPROFILE '.m2\repository'
$jarRel = @(
    'org\springframework\boot\spring-boot\2.7.18\spring-boot-2.7.18.jar',
    'org\springframework\boot\spring-boot-autoconfigure\2.7.18\spring-boot-autoconfigure-2.7.18.jar',
    'org\springframework\spring-core\5.3.31\spring-core-5.3.31.jar',
    'org\springframework\spring-context\5.3.31\spring-context-5.3.31.jar',
    'org\springframework\spring-beans\5.3.31\spring-beans-5.3.31.jar',
    'org\springframework\spring-aop\5.3.31\spring-aop-5.3.31.jar',
    'org\springframework\spring-expression\5.3.31\spring-expression-5.3.31.jar',
    'org\springframework\spring-jcl\5.3.31\spring-jcl-5.3.31.jar',
    'org\springframework\spring-web\5.3.31\spring-web-5.3.31.jar',
    'org\springframework\spring-webmvc\5.3.31\spring-webmvc-5.3.31.jar',
    'org\springframework\spring-jdbc\5.3.31\spring-jdbc-5.3.31.jar',
    'org\springframework\spring-tx\5.3.31\spring-tx-5.3.31.jar',
    'org\apache\tomcat\embed\tomcat-embed-core\9.0.83\tomcat-embed-core-9.0.83.jar',
    'org\apache\tomcat\embed\tomcat-embed-el\9.0.83\tomcat-embed-el-9.0.83.jar',
    'org\apache\tomcat\embed\tomcat-embed-websocket\9.0.83\tomcat-embed-websocket-9.0.83.jar',
    'com\fasterxml\jackson\core\jackson-databind\2.13.5\jackson-databind-2.13.5.jar',
    'com\fasterxml\jackson\core\jackson-core\2.13.5\jackson-core-2.13.5.jar',
    'com\fasterxml\jackson\core\jackson-annotations\2.13.5\jackson-annotations-2.13.5.jar',
    'com\fasterxml\jackson\datatype\jackson-datatype-jdk8\2.13.5\jackson-datatype-jdk8-2.13.5.jar',
    'com\fasterxml\jackson\datatype\jackson-datatype-jsr310\2.13.5\jackson-datatype-jsr310-2.13.5.jar',
    'com\fasterxml\jackson\module\jackson-module-parameter-names\2.13.5\jackson-module-parameter-names-2.13.5.jar',
    'org\yaml\snakeyaml\1.30\snakeyaml-1.30.jar',
    'ch\qos\logback\logback-classic\1.2.12\logback-classic-1.2.12.jar',
    'ch\qos\logback\logback-core\1.2.12\logback-core-1.2.12.jar',
    'org\slf4j\slf4j-api\1.7.36\slf4j-api-1.7.36.jar',
    'org\slf4j\jul-to-slf4j\1.7.36\jul-to-slf4j-1.7.36.jar',
    'org\apache\logging\log4j\log4j-to-slf4j\2.17.2\log4j-to-slf4j-2.17.2.jar',
    'org\apache\logging\log4j\log4j-api\2.17.2\log4j-api-2.17.2.jar',
    'jakarta\annotation\jakarta.annotation-api\1.3.5\jakarta.annotation-api-1.3.5.jar',
    'org\mybatis\mybatis\3.5.16\mybatis-3.5.16.jar',
    'org\mybatis\mybatis-spring\2.1.2\mybatis-spring-2.1.2.jar',
    'com\h2database\h2\2.1.214\h2-2.1.214.jar'
)
$cpEntries = New-Object System.Collections.Generic.List[string]
foreach ($rel in $jarRel) {
    $p = Join-Path $m2 $rel
    if (!(Test-Path -LiteralPath $p)) { throw "Missing offline dependency: $p" }
    $cpEntries.Add($p)
}
$cp = $cpEntries -join ';'
$javaCmd = Get-Command java -ErrorAction Stop
$javacCmd = Get-Command javac -ErrorAction Stop
$java = $javaCmd.Source
$javac = $javacCmd.Source
$versionProc = Start-Process -FilePath $java -ArgumentList @('-version') -RedirectStandardOutput (Join-Path $work 'java-version.out') -RedirectStandardError (Join-Path $work 'java-version.err') -PassThru -WindowStyle Hidden
$versionProc.WaitForExit(15000) | Out-Null
$versionText = (Get-Content -LiteralPath (Join-Path $work 'java-version.err') -Raw) + (Get-Content -LiteralPath (Join-Path $work 'java-version.out') -Raw)
if ($versionText -notmatch '"17\.') { throw "JDK 17 required, got: $versionText" }
$jarSha = Get-Sha256 $jarPath
$jarSize = (Get-Item -LiteralPath $jarPath).Length
$jarEntries = @(& jar tf $jarPath 2>&1)
if ($jarEntries -notcontains 'dev/echo/agent/EchoAgent.class') { throw "Agent jar missing dev/echo/agent/EchoAgent.class: $jarPath" }
$agentVersionLabel = [IO.Path]::GetFileName($jarPath)

# ---------------------------------------------------------------------------
# 夹具准备与编译
# ---------------------------------------------------------------------------
$fixtures = Join-Path $PSScriptRoot 'fixtures'
$srcDir = Join-Path $work 'src'
$classesDir = Join-Path $work 'classes'
$jdiClasses = Join-Path $work 'jdi-classes'
$mapperDir = Join-Path $work 'mapper'
$runDir = Join-Path $work 'run'
$reloadRootDir = Join-Path $work 'reload-root'
New-Item -ItemType Directory -Force -Path $srcDir, $classesDir, $jdiClasses, $mapperDir, $runDir | Out-Null
if ($ReloadMode) { New-Item -ItemType Directory -Force -Path $reloadRootDir | Out-Null }
Copy-Item -Path (Join-Path $fixtures 'src\*') -Destination $srcDir -Recurse -Force
$methodTemplate = Get-Content -LiteralPath (Join-Path $fixtures 'templates\MethodTarget.java.template') -Raw
$xmlTemplate = Get-Content -LiteralPath (Join-Path $fixtures 'templates\BenchMapper.xml.template') -Raw
$urlXmlTemplate = Get-Content -LiteralPath (Join-Path $fixtures 'templates\BenchUrlMapper.xml.template') -Raw
$mybatisConfigTemplate = Get-Content -LiteralPath (Join-Path $fixtures 'templates\mybatis-config.xml.template') -Raw
$methodSrc = Join-Path $srcDir 'bench011\app\MethodTarget.java'
$mapperXml = Join-Path $mapperDir 'BenchMapper.xml'
$urlMapperXml = Join-Path $mapperDir 'BenchUrlMapper.xml'
$urlMapperXmlUrl = 'file:///' + ($urlMapperXml -replace '\\', '/')
Write-Utf8 (Join-Path $mapperDir 'mybatis-config.xml') ($mybatisConfigTemplate.Replace('__MAPPER_URL__', $urlMapperXmlUrl))
$lastXmlMtime = @{}
function Write-MethodSource([int]$value) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    Write-Utf8 $methodSrc ($methodTemplate -replace '__VALUE__', [string]$value)
    $sw.Stop()
    return [math]::Round($sw.Elapsed.TotalMilliseconds, 3)
}
function Write-MapperText([string]$path, [string]$text) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    Write-Utf8 $path $text
    $mtime = [long]((Get-Item -LiteralPath $path).LastWriteTimeUtc.ToFileTimeUtc() / 10000)
    $previous = if ($script:lastXmlMtime.ContainsKey($path)) { [long]$script:lastXmlMtime[$path] } else { [long]0 }
    if ($mtime -le $previous) {
        Start-Sleep -Milliseconds 20
        Write-Utf8 $path $text
        $mtime = [long]((Get-Item -LiteralPath $path).LastWriteTimeUtc.ToFileTimeUtc() / 10000)
    }
    $script:lastXmlMtime[$path] = $mtime
    $sw.Stop()
    return [ordered]@{ ms = [math]::Round($sw.Elapsed.TotalMilliseconds, 3); mtime_ms = (Get-Item -LiteralPath $path).LastWriteTimeUtc.ToFileTimeUtc() / 10000 }
}
function Write-MapperXml([string]$value, [string]$urlValue = '') {
    if ([string]::IsNullOrEmpty($urlValue)) { $urlValue = $value }
    $main = Write-MapperText $mapperXml ($xmlTemplate -replace '__VALUE__', $value)
    $url = Write-MapperText $urlMapperXml ($urlXmlTemplate -replace '__VALUE__', $urlValue)
    return [ordered]@{
        ms = $main.ms
        mtime_ms = $main.mtime_ms
        url_ms = $url.ms
        url_mtime_ms = $url.mtime_ms
        total_ms = [math]::Round($main.ms + $url.ms, 3)
    }
}
Write-MethodSource 1 | Out-Null
$initialXml = Write-MapperXml 'XML_V1'

$appSources = @(
    (Join-Path $srcDir 'bench011\app\BenchApp.java'),
    (Join-Path $srcDir 'bench011\app\BenchConfig.java'),
    (Join-Path $srcDir 'bench011\app\BenchController.java'),
    (Join-Path $srcDir 'bench011\app\MethodTarget.java'),
    (Join-Path $srcDir 'bench011\mapper\BenchMapper.java'),
    (Join-Path $srcDir 'bench011\mapper\BenchUrlMapper.java'),
    (Join-Path $srcDir 'bench011\diag\MyBatisReparseProbe.java')
)
$compileApp = Invoke-Captured $javac (@('-g', '-encoding', 'UTF-8', '-cp', $cp, '-d', $classesDir) + $appSources) (Join-Path $work 'javac-fixture.out') (Join-Path $work 'javac-fixture.err')
if ($compileApp.exit -ne 0) { throw "Fixture javac failed: $($compileApp.err)$($compileApp.out)" }
$compileJdi = Invoke-Captured $javac @('--add-modules', 'jdk.jdi', '-encoding', 'UTF-8', '-d', $jdiClasses, (Join-Path $srcDir 'bench011\jdi\JdiRedefiner.java')) (Join-Path $work 'javac-jdi.out') (Join-Path $work 'javac-jdi.err')
if ($compileJdi.exit -ne 0) { throw "JDI driver javac failed: $($compileJdi.err)$($compileJdi.out)" }

# ---------------------------------------------------------------------------
# 启动独立临时 Java 子进程（仅 127.0.0.1 随机端口）
# ---------------------------------------------------------------------------
$agentConfig = Join-Path $runDir 'agent.properties'
if ($ReloadMode) {
    $reloadRootSlash = $reloadRootDir -replace '\\', '/'
    Write-Utf8 $agentConfig "mode=reload`nroot.0=$reloadRootSlash`n"
} else {
    Write-Utf8 $agentConfig "mode=refresh-only`n"
}
$agentConfigSlash = $agentConfig -replace '\\', '/'
$statusPath = Join-Path $runDir 'status.json'
$requestPath = Join-Path $runDir 'refresh-request.json'
$stopFile = Join-Path $runDir 'stop.flag'
$appOut = Join-Path $runDir 'app.out.log'
$appErr = Join-Path $runDir 'app.err.log'
$jdiCmdFile = Join-Path $runDir 'jdi-command.txt'
$jdiResultFile = Join-Path $runDir 'jdi-result.txt'
$jdiReady = Join-Path $runDir 'jdi-ready.flag'
$jdiStop = Join-Path $runDir 'jdi-stop.flag'
$jdiOut = Join-Path $runDir 'jdi.out.log'
$jdiErr = Join-Path $runDir 'jdi.err.log'

$result = [ordered]@{
    benchmark = 'bench011'
    status = 'running'
    scope = if ($ReloadMode) { '独立临时 JVM + 真实 Spring Boot/MyBatis/H2 + HTTP（Echo Agent mode=reload，root.0 为隔离可写测试类目录，避免与 JDI 扫描同一测试类争抢）；不是 IDE 端到端基准' } else { '独立临时 JVM + 真实 Spring Boot/MyBatis/H2 + HTTP；不是 IDE 端到端基准' }
    timestamp_utc = [DateTime]::UtcNow.ToString('o')
    jar = [ordered]@{ path = $jarPath; sha256 = $jarSha; size = $jarSize; label = $agentVersionLabel }
    environment = [ordered]@{
        java = ($versionText -replace '\r?\n', ' ').Trim()
        java_path = $java
        javac_path = $javac
        os = [Environment]::OSVersion.VersionString
        rounds = $Rounds
        m2 = $m2
        spring_boot = '2.7.18'
        mybatis = '3.5.16'
        mybatis_spring = '2.1.2'
        h2 = '2.1.214'
        fixture_compile_ms = [math]::Round(($compileApp.ms + $compileJdi.ms), 3)
        agent_mode = $agentMode
        agent_class_root = if ($ReloadMode) { $reloadRootDir } else { $null }
    }
    process = [ordered]@{}
    engine = [ordered]@{
        method_hot_reload = 'debug-JDI (com.sun.jdi.VirtualMachine.redefineClasses)；不是 Echo Agent 自动扫描重载'
        spring_and_mybatis_xml = "Echo Agent ($agentVersionLabel) mode=$agentMode -> SpringRefresher + MyBatisXmlReloader"
    }
    assertions = [ordered]@{}
    fresh_xml_first_change_probe = $null
    invalid_xml_recovery = $null
    rounds = @()
    stats = [ordered]@{}
    unmeasured = [ordered]@{}
    product_defects = @()
    artifacts = [ordered]@{
        result_file = $resultPath
        summary_file = $summaryPath
        report_file = $reportPath
        work_dir = $work
        app_out = $appOut
        app_err = $appErr
        jdi_out = $jdiOut
        jdi_err = $jdiErr
    }
    cleanup = [ordered]@{}
}

$appProc = $null
$jdiProc = $null
$http = $null
$failure = $null
$probeRecord = $null
$roundRecords = New-Object System.Collections.Generic.List[object]
$session = ''
$baseUrl = ''
$initialFactoryIdentity = $null
$initialConfigurationIdentity = $null
$initialMapperIdentity = $null
$lastMethodValue = 1
$lastXmlValue = 'XML_V1'
$lastUrlXmlValue = 'XML_V1'
$seq = 0
$xmlReloadLogCount = 0
$productDefects = New-Object System.Collections.Generic.List[object]
$invalidRecord = $null

function Invoke-HttpGet([string]$path) {
    $url = $baseUrl + $path
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $text = $script:http.GetStringAsync($url).GetAwaiter().GetResult()
    $sw.Stop()
    return [ordered]@{ body = $text; json = ($text | ConvertFrom-Json); ms = [math]::Round($sw.Elapsed.TotalMilliseconds, 3) }
}
try {
    $appArgs = @(
        '-agentlib:jdwp=transport=dt_socket,server=y,suspend=n,address=127.0.0.1:0',
        "-javaagent:$jarSlash=$agentConfigSlash",
        '-cp', "$classesDir;$cp",
        'bench011.app.BenchApp', $mapperXml, $stopFile
    )
    $appArgLine = (($appArgs | ForEach-Object { Quote-Arg $_ }) -join ' ')
    $appProc = Start-Process -FilePath $java -ArgumentList $appArgLine -WorkingDirectory $runDir -RedirectStandardOutput $appOut -RedirectStandardError $appErr -PassThru -WindowStyle Hidden
    $appReady = Wait-FileRegex $appOut 'APP_READY port=(\d+) pid=(\d+)' 'APP_READY' 60000
    $httpPort = [int]$appReady[1]
    $appPid = [string]$appReady[2]
    if ($appPid -ne [string]$appProc.Id) { throw "APP_READY pid=$appPid differs from child process $($appProc.Id)" }
    $jdwpMatch = Wait-FileRegex $appOut 'Listening for transport dt_socket at address: (\d+)' 'JDWP port' 20000
    $jdwpPort = [int]$jdwpMatch[1]
    $baseUrl = "http://127.0.0.1:$httpPort"
    $handler = New-Object System.Net.Http.HttpClientHandler
    $handler.UseProxy = $false
    $http = New-Object System.Net.Http.HttpClient($handler)
    $http.Timeout = [TimeSpan]::FromSeconds(30)
    $readyStatus = Wait-Status $statusPath { param($s) $s.state -eq 'ready' -and $s.pid -eq $appPid } 'Echo Agent ready' 15000
    if ([string]$readyStatus.mode -ne $agentMode) { throw "Agent mode is not ${agentMode}: $($readyStatus.mode)" }
    $session = [string]$readyStatus.session
    if ([string]::IsNullOrWhiteSpace($session)) { throw 'Echo Agent returned empty session UUID' }

    $jdiArgs = @('--add-modules', 'jdk.jdi', '-cp', $jdiClasses, 'bench011.jdi.JdiRedefiner', [string]$jdwpPort, $jdiCmdFile, $jdiResultFile, $jdiReady, $jdiStop)
    $jdiArgLine = (($jdiArgs | ForEach-Object { Quote-Arg $_ }) -join ' ')
    $jdiProc = Start-Process -FilePath $java -ArgumentList $jdiArgLine -WorkingDirectory $runDir -RedirectStandardOutput $jdiOut -RedirectStandardError $jdiErr -PassThru -WindowStyle Hidden
    $jdiDeadline = [DateTime]::UtcNow.AddSeconds(20)
    while (!(Test-Path -LiteralPath $jdiReady)) {
        if ($jdiProc.HasExited) {
            $jout = if (Test-Path -LiteralPath $jdiOut) { Get-Content -LiteralPath $jdiOut -Raw } else { '' }
            $jerr = if (Test-Path -LiteralPath $jdiErr) { Get-Content -LiteralPath $jdiErr -Raw } else { '' }
            throw "JDI driver exited before ready: $jout $jerr"
        }
        if ([DateTime]::UtcNow -gt $jdiDeadline) { throw 'Timed out waiting for JDI driver ready' }
        Start-Sleep -Milliseconds 25
    }

    $result.process = [ordered]@{
        java_pid = [string]$appProc.Id
        http_address = "127.0.0.1:$httpPort"
        jdwp_address = "127.0.0.1:$jdwpPort"
        agent_status_pid = [string]$readyStatus.pid
        agent_session = $session
        agent_mode = [string]$readyStatus.mode
        method_engine = 'debug-jdi'
        spring_engine = "echo-agent:$agentVersionLabel"
    }
    if ($ReloadMode) { $result.process.agent_class_root = $reloadRootDir }

    $initialStatus = (Invoke-HttpGet '/status').json
    $result.process.mybatis_loaded_resources = $initialStatus.loadedResources
    $result.process.mybatis_sql_initial = [string]$initialStatus.sql
    $result.process.mybatis_url_sql_initial = [string]$initialStatus.urlSql
    $result.process.http_status_initial = $initialStatus
    if ([string]$initialStatus.pid -ne [string]$appProc.Id) { throw "HTTP /status pid $($initialStatus.pid) != $($appProc.Id)" }
    if ([int]$initialStatus.methodValue -ne 1) { throw "Initial method value is $($initialStatus.methodValue), expected 1" }
    if ([string]$initialStatus.xmlValue -ne 'XML_V1') { throw "Initial xml value is $($initialStatus.xmlValue), expected XML_V1" }
    if ([string]$initialStatus.urlXmlValue -ne 'XML_V1') { throw "Initial urlXmlValue is $($initialStatus.urlXmlValue), expected XML_V1" }
    $initialFactoryIdentity = [int]$initialStatus.factoryIdentity
    $initialConfigurationIdentity = [int]$initialStatus.configurationIdentity
    $initialMapperIdentity = [int]$initialStatus.mapperIdentity
    if (($initialStatus.loadedResources -join ';') -notmatch 'BenchMapper\.xml') {
        throw "MyBatis loadedResources does not contain BenchMapper.xml: $($initialStatus.loadedResources -join ',')"
    }
    if (($initialStatus.loadedResources -join ';') -notmatch 'BenchUrlMapper\.xml') {
        throw "MyBatis loadedResources does not contain BenchUrlMapper.xml: $($initialStatus.loadedResources -join ',')"
    }
    $hasFileBracketResource = ($initialStatus.loadedResources | Where-Object { $_ -match '^file \[.*BenchMapper\.xml\]$' }).Count -gt 0
    $hasFileUrlResource = ($initialStatus.loadedResources | Where-Object { $_ -match '^file:.*BenchUrlMapper\.xml$' }).Count -gt 0
    if (!$hasFileBracketResource) { throw "Standard MyBatis-Spring 'file [绝对路径]' resource not observed: $($initialStatus.loadedResources -join ',')" }
    if (!$hasFileUrlResource) { throw "MyBatis 'file:' URL resource not observed: $($initialStatus.loadedResources -join ',')" }
    $result.process.mybatis_resource_forms = [ordered]@{
        file_bracket_absolute = $hasFileBracketResource
        file_url = $hasFileUrlResource
    }
    $xmBefore = Invoke-HttpGet '/xml'
    if ([string]$xmBefore.json.xmlValue -ne 'XML_V1') { throw "Initial HTTP /xml returned $($xmBefore.json.xmlValue)" }
    if ([string]$xmBefore.json.urlXmlValue -ne 'XML_V1') { throw "Initial HTTP /xml urlXmlValue returned $($xmBefore.json.urlXmlValue)" }

    # -----------------------------------------------------------------------
    # 0) 首个 XML 修改直接刷新：记录 0.10.x 首次刷新基线缺陷证据（若有）
    # -----------------------------------------------------------------------
    $xmlReloadLogCount = Get-LogMatchCount $appOut '\[Echo Agent\] Reloaded MyBatis XML:'
    $probeSave = Write-MapperXml 'XML_PROBE'
    $seq++
    $probeReq = "{`"seq`":$seq,`"target`":`"$session`",`"session`":`"bench011`",`"classes`":[`"bench011.app.XmlProbe`"],`"error`":null}"
    $probeReqSw = [Diagnostics.Stopwatch]::StartNew()
    $probeWriteSw = [Diagnostics.Stopwatch]::StartNew()
    Write-AtomicUtf8 $requestPath $probeReq
    $probeWriteSw.Stop()
    $probeReceipt = Wait-Status $statusPath { param($s) [long]$s.request_seq -eq [long]$seq } 'probe refresh receipt' 10000
    $probeReqSw.Stop()
    $probeReceiptMs = [math]::Round($probeReqSw.Elapsed.TotalMilliseconds, 3)
    $probeHttp = Invoke-HttpGet '/xml'
    $probeMessage = [string]$probeReceipt.message
    $probeReloaded = ($probeReceipt.state -eq 'refreshed') -and ($probeMessage -match 'MyBatis XML: 2 reloaded, 0 failed') -and ([string]$probeHttp.json.xmlValue -eq 'XML_PROBE') -and ([string]$probeHttp.json.urlXmlValue -eq 'XML_PROBE')
    $probeRecord = [ordered]@{
        purpose = '在未预热 MyBatisXmlReloader 的情况下同时修改 file [绝对路径] 与 file: URL 两个 Mapper XML 并发送首个 refresh request，验证两类路径首次修改都能被重载'
        xml_before = $lastXmlValue
        url_xml_before = $lastUrlXmlValue
        xml_written = 'XML_PROBE'
        url_xml_written = 'XML_PROBE'
        save_xml_ms = $probeSave.ms
        xml_mtime_ms = $probeSave.mtime_ms
        save_url_xml_ms = $probeSave.url_ms
        url_xml_mtime_ms = $probeSave.url_mtime_ms
        request_seq = $seq
        request_json = $probeReq
        request_write_ms = [math]::Round($probeWriteSw.Elapsed.TotalMilliseconds, 3)
        request_to_receipt_ms = $probeReceiptMs
        agent_refresh_ms = [long]$probeReceipt.refresh_ms
        agent_spring_ms = [long]$probeReceipt.spring_ms
        agent_xml_ms = [long]$probeReceipt.xml_ms
        receipt = [ordered]@{
            state = [string]$probeReceipt.state
            message = $probeMessage
            request_seq = [long]$probeReceipt.request_seq
            pid = [string]$probeReceipt.pid
            session = [string]$probeReceipt.session
        }
        http_xml_after = [string]$probeHttp.json.xmlValue
        url_http_xml_after = [string]$probeHttp.json.urlXmlValue
        first_change_reloaded = $probeReloaded
    }
    if ($probeReceipt.state -eq 'refreshed' -and $probeMessage -match 'MyBatis XML: 2 reloaded, 0 failed') {
        $lastXmlValue = 'XML_PROBE'
        $lastUrlXmlValue = 'XML_PROBE'
    }
    if (-not $probeReloaded -and [string]$probeReceipt.pid -eq [string]$appProc.Id -and [string]$probeReceipt.session -eq $session) {
        $lastXmlValue = [string]$probeHttp.json.xmlValue
        $lastUrlXmlValue = [string]$probeHttp.json.urlXmlValue
        $productDefects.Add([ordered]@{
            id = 'mybatis-xml-first-change-skipped'
            severity = 'high'
            summary = "Echo Agent 首次 refresh 未同时重载 file [绝对路径] 与 file: URL 两个 Mapper.xml 的首次修改"
            evidence = [ordered]@{
                jar = $jarPath
                jar_sha256 = $jarSha
                request_seq = $seq
                request_json = $probeReq
                receipt = $probeReceipt
                http_xml_before = 'XML_V1'
                xml_file_written = 'XML_PROBE'
                http_xml_after = [string]$probeHttp.json.xmlValue
                url_http_xml_after = [string]$probeHttp.json.urlXmlValue
                agent_log_tail = (Get-Content -LiteralPath $appOut -Tail 12 -ErrorAction SilentlyContinue)
            }
        })
    }
    $result.fresh_xml_first_change_probe = $probeRecord

    # -----------------------------------------------------------------------
    # 1..N 多轮：保存源码 -> javac -> JDI 重定义 -> HTTP 可见 -> 保存 XML -> refresh -> HTTP 可见
    # -----------------------------------------------------------------------
    for ($r = 1; $r -le $Rounds; $r++) {
        $round = [ordered]@{ round = $r }
        $roundError = $null
        try {
            $expectedMethodBefore = $lastMethodValue
            $expectedMethodAfter = $r + 1
            $reqJson = $null
            $methodBefore = Invoke-HttpGet '/method'
            if ([int]$methodBefore.json.methodValue -ne $expectedMethodBefore) {
                throw "round $r HTTP /method before=$($methodBefore.json.methodValue), expected $expectedMethodBefore"
            }
            if ([string]$methodBefore.json.pid -ne [string]$appProc.Id) { throw "round $r /method pid changed before reload" }

            $methodTotalSw = [Diagnostics.Stopwatch]::StartNew()
            $saveJavaMs = Write-MethodSource $expectedMethodAfter
            $round.method = [ordered]@{
                before_http_value = [int]$methodBefore.json.methodValue
                expected_after_value = $expectedMethodAfter
                save_java_ms = $saveJavaMs
            }
            $compile = Invoke-Captured $javac @('-g', '-encoding', 'UTF-8', '-cp', "$classesDir;$cp", '-d', $classesDir, $methodSrc) (Join-Path $work "javac-r$r.out") (Join-Path $work "javac-r$r.err")
            $round.method.javac_ms = [math]::Round($compile.ms, 3)
            if ($compile.exit -ne 0) { throw "round $r javac failed: $($compile.err)$($compile.out)" }
            $compiledClass = Join-Path $classesDir 'bench011\app\MethodTarget.class'
            if (!(Test-Path -LiteralPath $compiledClass)) { throw "round $r compiled class missing: $compiledClass" }

            $jdiDispatchSw = [Diagnostics.Stopwatch]::StartNew()
            $cmd = "$r|bench011.app.MethodTarget|$($compiledClass -replace '\\','/')"
            $jdiWriteSw = [Diagnostics.Stopwatch]::StartNew()
            Write-AtomicUtf8 $jdiCmdFile $cmd
            $jdiWriteSw.Stop()
            $resultDeadline = [DateTime]::UtcNow.AddSeconds(15)
            $jdiText = $null
            while ([DateTime]::UtcNow -lt $resultDeadline) {
                if (Test-Path -LiteralPath $jdiResultFile) {
                    try {
                        $candidate = Get-Content -LiteralPath $jdiResultFile -Raw -ErrorAction Stop
                        if ($candidate -match "^round=$r\|") { $jdiText = $candidate.Trim(); break }
                    } catch { }
                }
                if ($jdiProc.HasExited) { throw "JDI driver exited during round $r" }
                Start-Sleep -Milliseconds 2
            }
            if ($null -eq $jdiText) { throw "Timed out waiting for JDI round $r result" }
            $jdiDispatchSw.Stop()
            if ($jdiText -notmatch '\|status=OK(\||$)') { throw "JDI round $r failed: $jdiText" }
            $jdiMap = @{}
            foreach ($part in $jdiText -split '\|') {
                $kv = $part -split '=', 2
                if ($kv.Count -eq 2) { $jdiMap[$kv[0]] = $kv[1] }
            }
            $redefineMs = Get-Ms ([long]$jdiMap['total_ns'])
            $round.method.jdi_command_write_ms = [math]::Round($jdiWriteSw.Elapsed.TotalMilliseconds, 3)
            $round.method.jdi_command_to_result_ms = [math]::Round($jdiDispatchSw.Elapsed.TotalMilliseconds, 3)
            $round.method.redefine_ms = $redefineMs
            $round.method.jdi_suspend_ms = Get-Ms ([long]$jdiMap['suspend_ns'])
            $round.method.jdi_redefine_call_ms = Get-Ms ([long]$jdiMap['redefine_ns'])
            $round.method.jdi_resume_ms = Get-Ms ([long]$jdiMap['resume_ns'])
            $round.method.jdi_redefined_bytes = [int]$jdiMap['bytes']

            $visibleSw = [Diagnostics.Stopwatch]::StartNew()
            $methodAfter = Invoke-HttpGet '/method'
            $visibleSw.Stop()
            if ([int]$methodAfter.json.methodValue -ne $expectedMethodAfter) {
                throw "round $r HTTP /method after=$($methodAfter.json.methodValue), expected $expectedMethodAfter"
            }
            if ([string]$methodAfter.json.pid -ne [string]$appProc.Id) { throw "round $r /method pid changed after reload" }
            $methodTotalSw.Stop()
            $round.method.request_visible_ms = [math]::Round($visibleSw.Elapsed.TotalMilliseconds, 3)
            $round.method.http_roundtrip_ms = $methodAfter.ms
            $round.method.after_http_value = [int]$methodAfter.json.methodValue
            $round.method.total_save_to_visible_ms = [math]::Round($methodTotalSw.Elapsed.TotalMilliseconds, 3)
            $round.method.pid_after = [string]$methodAfter.json.pid
            $lastMethodValue = $expectedMethodAfter

            try {
                $xmlBefore = Invoke-HttpGet '/xml'
                $round.xml = [ordered]@{
                    before_http_value = [string]$xmlBefore.json.xmlValue
                    before_url_http_value = [string]$xmlBefore.json.urlXmlValue
                    expected_after_value = "XML_R$r"
                    expected_url_after_value = "URL_R$r"
                }
                $xmlWrite = Write-MapperXml "XML_R$r" "URL_R$r"
                $round.xml.save_xml_ms = $xmlWrite.ms
                $round.xml.xml_mtime_ms = $xmlWrite.mtime_ms
                $round.xml.url_save_xml_ms = $xmlWrite.url_ms
                $round.xml.url_xml_mtime_ms = $xmlWrite.url_mtime_ms
                $round.xml.total_save_xml_ms = $xmlWrite.total_ms
                $seq++
                $reqJson = "{`"seq`":$seq,`"target`":`"$session`",`"session`":`"bench011`",`"classes`":[`"bench011.app.MethodTarget`"],`"error`":null}"
                $refreshSw = [Diagnostics.Stopwatch]::StartNew()
                Write-AtomicUtf8 $requestPath $reqJson
                $refreshWriteDone = $refreshSw.Elapsed.TotalMilliseconds
                $receipt = Wait-Status $statusPath { param($s) [long]$s.request_seq -eq [long]$seq } "round $r refresh receipt seq=$seq" 10000
                $receiptObserved = $refreshSw.Elapsed.TotalMilliseconds
                $round.xml.refresh_request_seq = $seq
                $round.xml.refresh_request_json = $reqJson
                $round.xml.refresh_request_write_ms = [math]::Round($refreshWriteDone, 3)
                $round.xml.xml_refresh_request_to_receipt_ms = [math]::Round($receiptObserved, 3)
                $round.xml.receipt = [ordered]@{
                    state = [string]$receipt.state
                    message = [string]$receipt.message
                    request_seq = [long]$receipt.request_seq
                    request_target = [string]$receipt.request_target
                    pid = [string]$receipt.pid
                    session = [string]$receipt.session
                    refresh_ms = [long]$receipt.refresh_ms
                    spring_ms = [long]$receipt.spring_ms
                    xml_ms = [long]$receipt.xml_ms
                }
                if ([string]$receipt.pid -ne [string]$appProc.Id) { throw "round $r receipt pid $($receipt.pid) != $($appProc.Id)" }
                if ([string]$receipt.session -ne $session) { throw "round $r agent session changed" }
                if ($receipt.state -ne 'refreshed') { throw "round $r refresh state=$($receipt.state) message=$($receipt.message)" }
                if ([string]$receipt.request_target -ne $session) { throw "round $r receipt request_target=$($receipt.request_target)" }
                if (([string]$receipt.message) -notmatch 'MyBatis XML: 2 reloaded, 0 failed') {
                    throw "round $r receipt does not report MyBatis XML reloaded: $($receipt.message)"
                }
                $xmlVisibleSw = [Diagnostics.Stopwatch]::StartNew()
                $xmlAfter = Invoke-HttpGet '/xml'
                $xmlVisibleSw.Stop()
                if ([string]$xmlAfter.json.xmlValue -ne "XML_R$r") {
                    throw "round $r HTTP /xml after=$($xmlAfter.json.xmlValue), expected XML_R$r"
                }
                if ([string]$xmlAfter.json.urlXmlValue -ne "URL_R$r") {
                    throw "round $r HTTP /xml urlXmlValue after=$($xmlAfter.json.urlXmlValue), expected URL_R$r"
                }
                if ([string]$xmlAfter.json.pid -ne [string]$appProc.Id) { throw "round $r /xml pid changed" }
                $round.xml.receipt_to_http_visible_ms = [math]::Round($xmlVisibleSw.Elapsed.TotalMilliseconds, 3)
                $round.xml.http_roundtrip_ms = $xmlAfter.ms
                $round.xml.total_request_to_visible_ms = [math]::Round($refreshSw.Elapsed.TotalMilliseconds, 3)
                $round.xml.after_http_value = [string]$xmlAfter.json.xmlValue
                $round.xml.after_url_http_value = [string]$xmlAfter.json.urlXmlValue
                $refreshSw.Stop()
                $statusAfter = Invoke-HttpGet '/status'
                $round.xml.factory_identity_before = $initialFactoryIdentity
                $round.xml.factory_identity_after = [int]$statusAfter.json.factoryIdentity
                $round.xml.configuration_identity_before = $initialConfigurationIdentity
                $round.xml.configuration_identity_after = [int]$statusAfter.json.configurationIdentity
                $round.xml.sql_after = [string]$statusAfter.json.sql
                $round.xml.url_sql_after = [string]$statusAfter.json.urlSql
                $round.xml.url_http_value = [string]$statusAfter.json.urlXmlValue
                $round.xml.pid_after_http = [string]$statusAfter.json.pid
                if ([int]$statusAfter.json.factoryIdentity -ne $initialFactoryIdentity) { throw "round $r SqlSessionFactory identity changed" }
                if ([int]$statusAfter.json.configurationIdentity -ne $initialConfigurationIdentity) { throw "round $r MyBatis Configuration identity changed" }
                if ([string]$statusAfter.json.pid -ne [string]$appProc.Id) { throw "round $r /status pid changed" }
                if (([string]$statusAfter.json.sql) -notmatch "XML_R$r") { throw "round ${r} SQL does not contain XML_R${r}: $($statusAfter.json.sql)" }
                if (([string]$statusAfter.json.urlSql) -notmatch "URL_R$r") { throw "round ${r} url SQL does not contain URL_R${r}: $($statusAfter.json.urlSql)" }
                $newLogCount = Get-LogMatchCount $appOut '\[Echo Agent\] Reloaded MyBatis XML:'
                $round.xml.reload_log_count_before = $xmlReloadLogCount
                $round.xml.reload_log_count_after = $newLogCount
                $round.xml.reload_log_incremented = ($newLogCount -ge ($xmlReloadLogCount + 2))
                if (!$round.xml.reload_log_incremented) { throw "round $r agent log did not record Reloaded MyBatis XML" }
                $xmlReloadLogCount = $newLogCount
                $lastXmlValue = "XML_R$r"
                $lastUrlXmlValue = "URL_R$r"
                $round.xml.status = 'passed'
                $round.status = 'passed'
            }
            catch {
                $xmlError = $_.Exception.Message
                $afterXmlValue = $null
                $afterUrlXmlValue = $null
                try {
                    $afterXml = (Invoke-HttpGet '/xml').json
                    $afterXmlValue = [string]$afterXml.xmlValue
                    $afterUrlXmlValue = [string]$afterXml.urlXmlValue
                } catch { }
                if ($round.xml) {
                    $round.xml.status = 'failed'
                    $round.xml.error = $xmlError
                    $round.xml.after_http_value = $afterXmlValue
                    $round.xml.after_url_http_value = $afterUrlXmlValue
                } else {
                    $round.xml = [ordered]@{ status = 'failed'; error = $xmlError }
                }
                $round.status = 'failed'
                $round.error = $xmlError
                $defect = [ordered]@{
                    id = "mybatis-xml-reload-failed-round-$r"
                    severity = 'high'
                    summary = "修改实际 Mapper.xml 后通过 Echo Agent refresh 刷新失败，XML 结果未变为 XML_R$r"
                    evidence = [ordered]@{
                        jar = $jarPath
                        jar_sha256 = $jarSha
                        round = $r
                        request_seq = $seq
                        request_json = $reqJson
                        receipt = $round.xml.receipt
                        xml_before = if ($round.xml.Contains('before_http_value')) { $round.xml.before_http_value } else { $null }
                        xml_written = "XML_R$r"
                        url_xml_written = "URL_R$r"
                        http_xml_after = $round.xml.after_http_value
                        url_http_xml_after = $round.xml.after_url_http_value
                        app_stderr_tail = (Get-Content -LiteralPath $appErr -Tail 12 -ErrorAction SilentlyContinue)
                        app_stdout_tail = (Get-Content -LiteralPath $appOut -Tail 12 -ErrorAction SilentlyContinue)
                    }
                }
                $productDefects.Add($defect)
            }
        }
        catch {
            $roundError = $_.Exception.Message
            $round.status = 'failed'
            $round.error = $roundError
        }
        $roundRecords.Add($round)
        if ($roundError) { throw "Round $r method stage failed: $roundError" }
    }

    # -----------------------------------------------------------------------
    # 2) 无效 XML：不得误报成功，保留旧查询；恢复有效 XML 后可重试并生效
    # -----------------------------------------------------------------------
    try {
        $brokenText = '<?xml version="1.0" encoding="UTF-8"?><mapper namespace="bench011.mapper.BenchMapper"><select id="selectXmlValue" resultType="java.lang.String">SELECT ''XML_BROKEN'' AS RESULT'
        $invalidSave = Write-MapperText $mapperXml $brokenText
        $seq++
        $invalidReq = "{`"seq`":$seq,`"target`":`"$session`",`"session`":`"bench011`",`"classes`":[`"bench011.app.MethodTarget`"],`"error`":null}"
        $invalidSw = [Diagnostics.Stopwatch]::StartNew()
        Write-AtomicUtf8 $requestPath $invalidReq
        $invalidReceipt = Wait-Status $statusPath { param($s) [long]$s.request_seq -eq [long]$seq } "invalid xml refresh receipt seq=$seq" 10000
        $invalidReceiptMs = [math]::Round($invalidSw.Elapsed.TotalMilliseconds, 3)
        $invalidHttp = Invoke-HttpGet '/xml'
        $invalidStatus = Invoke-HttpGet '/status'
        $invalidMessage = [string]$invalidReceipt.message
        $invalidKeepsOld = ([string]$invalidHttp.json.xmlValue -eq $lastXmlValue) -and ([string]$invalidHttp.json.urlXmlValue -eq $lastUrlXmlValue)
        $invalidReportedFailure = ([string]$invalidReceipt.state -eq 'refresh_failed') -and ($invalidMessage -match 'MyBatis XML: 0 reloaded, 1 failed')
        $invalidIdentityKept = ([int]$invalidStatus.json.factoryIdentity -eq $initialFactoryIdentity) -and ([int]$invalidStatus.json.configurationIdentity -eq $initialConfigurationIdentity) -and ([string]$invalidStatus.json.pid -eq [string]$appProc.Id)

        $recoverySave = Write-MapperText $mapperXml ($xmlTemplate -replace '__VALUE__', 'XML_RECOVERED')
        $seq++
        $recoveryReq = "{`"seq`":$seq,`"target`":`"$session`",`"session`":`"bench011`",`"classes`":[`"bench011.app.MethodTarget`"],`"error`":null}"
        $recoverySw = [Diagnostics.Stopwatch]::StartNew()
        Write-AtomicUtf8 $requestPath $recoveryReq
        $recoveryReceipt = Wait-Status $statusPath { param($s) [long]$s.request_seq -eq [long]$seq } "recovery refresh receipt seq=$seq" 10000
        $recoveryReceiptMs = [math]::Round($recoverySw.Elapsed.TotalMilliseconds, 3)
        $recoveryHttpSw = [Diagnostics.Stopwatch]::StartNew()
        $recoveryHttp = Invoke-HttpGet '/xml'
        $recoveryHttpSw.Stop()
        $recoveryStatus = Invoke-HttpGet '/status'
        $recoveryMessage = [string]$recoveryReceipt.message
        $recoveryOk = ([string]$recoveryReceipt.state -eq 'refreshed') -and ($recoveryMessage -match 'MyBatis XML: 1 reloaded, 0 failed') -and ([string]$recoveryHttp.json.xmlValue -eq 'XML_RECOVERED')
        $recoveryIdentityKept = ([int]$recoveryStatus.json.factoryIdentity -eq $initialFactoryIdentity) -and ([int]$recoveryStatus.json.configurationIdentity -eq $initialConfigurationIdentity) -and ([string]$recoveryStatus.json.pid -eq [string]$appProc.Id)
        $recoveryUrlKept = ([string]$recoveryHttp.json.urlXmlValue -eq $lastUrlXmlValue)
        $logAfterRecovery = Get-LogMatchCount $appOut '\[Echo Agent\] Reloaded MyBatis XML:'
        $invalidRecord = [ordered]@{
            purpose = '写入无效 Mapper XML：必须回执 refresh_failed、HTTP 查询保留旧值；恢复有效 XML 后重试应成功并换为新值'
            invalid_xml = $brokenText
            invalid_save_xml_ms = $invalidSave.ms
            invalid_request_seq = $seq - 1
            invalid_request_json = $invalidReq
            invalid_request_to_receipt_ms = $invalidReceiptMs
            invalid_receipt_state = [string]$invalidReceipt.state
            invalid_receipt_message = $invalidMessage
            invalid_http_xml_value = [string]$invalidHttp.json.xmlValue
            invalid_http_url_xml_value = [string]$invalidHttp.json.urlXmlValue
            invalid_reported_failure = $invalidReportedFailure
            invalid_keeps_old_query = $invalidKeepsOld
            invalid_identity_kept = $invalidIdentityKept
            recovery_save_xml_ms = $recoverySave.ms
            recovery_request_seq = $seq
            recovery_request_json = $recoveryReq
            recovery_request_to_receipt_ms = $recoveryReceiptMs
            recovery_receipt_state = [string]$recoveryReceipt.state
            recovery_receipt_message = $recoveryMessage
            recovery_receipt_to_http_visible_ms = [math]::Round($recoveryHttpSw.Elapsed.TotalMilliseconds, 3)
            recovery_http_xml_value = [string]$recoveryHttp.json.xmlValue
            recovery_http_url_xml_value = [string]$recoveryHttp.json.urlXmlValue
            recovery_reloaded = $recoveryOk
            recovery_identity_kept = $recoveryIdentityKept
            recovery_url_unchanged = $recoveryUrlKept
            recovery_reload_log_incremented = ($logAfterRecovery -gt $xmlReloadLogCount)
        }
        $result.invalid_xml_recovery = $invalidRecord
        if (!$invalidReportedFailure) { throw "invalid XML was not reported as refresh_failed: state=$($invalidReceipt.state) message=$invalidMessage" }
        if (!$invalidKeepsOld) { throw "invalid XML changed query result: xml=$($invalidHttp.json.xmlValue) url=$($invalidHttp.json.urlXmlValue)" }
        if (!$invalidIdentityKept) { throw 'invalid XML changed PID or MyBatis identities' }
        if (!$recoveryOk) { throw "recovery after invalid XML failed: state=$($recoveryReceipt.state) message=$recoveryMessage xml=$($recoveryHttp.json.xmlValue)" }
        if (!$recoveryIdentityKept) { throw 'recovery changed PID or MyBatis identities' }
        if (!$recoveryUrlKept) { throw "recovery unexpectedly changed URL mapper value: $($recoveryHttp.json.urlXmlValue)" }
        if (!([long]$recoveryReceipt.refresh_ms -ge 0)) { throw 'recovery receipt missing timing fields' }
        $lastXmlValue = 'XML_RECOVERED'
    }
    catch {
        $invalidError = $_.Exception.Message
        if ($null -eq $invalidRecord) { $invalidRecord = [ordered]@{ purpose = '写入无效 Mapper XML 并恢复'; error = $invalidError } }
        else { $invalidRecord['error'] = $invalidError }
        $result.invalid_xml_recovery = $invalidRecord
        throw "Invalid XML recovery phase failed: $invalidError"
    }

    $roundArray = $roundRecords.ToArray()
    if ($productDefects.Count -gt 0) {
        $diagOut = Join-Path $work 'mybatis-reparse-diag.out'
        $diagErr = Join-Path $work 'mybatis-reparse-diag.err'
        $diag = Invoke-Captured $java @('-cp', "$classesDir;$cp", 'bench011.diag.MyBatisReparseProbe', $mapperXmlUrl) $diagOut $diagErr 30000
        $result.mybatis_reparse_diagnostic = [ordered]@{
            exit = $diag.exit
            probe_output = (($diag.out -split "`r?`n") | Where-Object { $_ -match '^(FIRST_PARSE|SECOND_PARSE)' })
            stderr = $diag.err.Trim()
        }
    }

    $allMethodOk = ($roundArray.Count -eq $Rounds) -and (($roundArray | Where-Object { $_.method -and [int]$_.method.after_http_value -eq [int]$_.method.expected_after_value -and [string]$_.method.pid_after -eq [string]$appProc.Id }).Count -eq $Rounds)
    $allXmlOk = ($roundArray.Count -eq $Rounds) -and (($roundArray | Where-Object { $_.xml -and $_.xml.status -eq 'passed' }).Count -eq $Rounds)
    $allReceiptIdentityOk = ($roundArray.Count -eq $Rounds) -and (($roundArray | Where-Object { $_.xml -and $_.xml.receipt -and [string]$_.xml.receipt.pid -eq [string]$appProc.Id -and [string]$_.xml.receipt.session -eq $session }).Count -eq $Rounds)
    $probeOk = ($null -ne $probeRecord) -and [bool]$probeRecord.first_change_reloaded
    $invalidRec = $result.invalid_xml_recovery
    $invalidOk = ($null -ne $invalidRec) -and [bool]$invalidRec.invalid_reported_failure -and [bool]$invalidRec.invalid_keeps_old_query -and [bool]$invalidRec.recovery_reloaded -and [bool]$invalidRec.invalid_identity_kept -and [bool]$invalidRec.recovery_identity_kept
    $formsOk = ($result.process.mybatis_resource_forms.file_bracket_absolute -eq $true) -and ($result.process.mybatis_resource_forms.file_url -eq $true)
    $coreOk = $allMethodOk -and $allXmlOk -and $allReceiptIdentityOk -and $probeOk -and $invalidOk -and $productDefects.Count -eq 0
    $result.assertions = [ordered]@{
        same_java_pid_http_requests = $allMethodOk
        method_hot_swap_via_jdi_redefineClasses = $allMethodOk
        method_http_value_changed_before_after = $allMethodOk
        mybatis_resource_forms_file_bracket_and_file_url = $formsOk
        mapper_xml_reloaded_by_product_MyBatisXmlReloader = ($allXmlOk -and $probeOk -and $invalidOk -and $productDefects.Count -eq 0)
        both_paths_first_change_reloaded = $probeOk
        both_paths_rounds_reloaded = $allXmlOk
        xml_http_value_changed_before_after = ($allXmlOk -and $productDefects.Count -eq 0)
        sqlsessionfactory_identity_unchanged = ($allXmlOk -and $invalidOk -and $productDefects.Count -eq 0)
        mybatis_configuration_identity_unchanged = ($allXmlOk -and $invalidOk -and $productDefects.Count -eq 0)
        refresh_receipt_pid_and_session_verified = $allReceiptIdentityOk
        agent_log_reload_lines_verified = ($allXmlOk -and $probeOk -and $productDefects.Count -eq 0)
        invalid_xml_reported_failure_not_success = ($null -ne $invalidRec) -and [bool]$invalidRec.invalid_reported_failure
        invalid_xml_keeps_old_sql = ($null -ne $invalidRec) -and [bool]$invalidRec.invalid_keeps_old_query
        recovery_after_invalid_xml_reloads_new_sql = ($null -ne $invalidRec) -and [bool]$invalidRec.recovery_reloaded
    }
    $result.status = if ($productDefects.Count -gt 0) { 'failed_product_defect' } elseif ($coreOk) { 'passed' } else { 'failed' }
}
catch {
    $failure = $_.Exception.Message
    $result.status = 'failed'
    $result.error = $failure
    $result.rounds = $roundRecords.ToArray()
    if ($null -ne $probeRecord) { $result.fresh_xml_first_change_probe = $probeRecord }
}
finally {
    try { Write-AtomicUtf8 $jdiStop "stop`n" } catch { }
    try { Write-Utf8 $stopFile "stop`n" } catch { }
    if ($jdiProc) {
        if (!$jdiProc.WaitForExit(3000)) { try { $jdiProc.Kill() } catch { } }
        try { $jdiProc.WaitForExit(3000) | Out-Null } catch { }
        $result.cleanup.jdi_driver_pid = $jdiProc.Id
        $result.cleanup.jdi_driver_exited = $jdiProc.HasExited
    }
    if ($appProc) {
        if (!$appProc.WaitForExit(6000)) { try { $appProc.Kill() } catch { } }
        try { $appProc.WaitForExit(4000) | Out-Null } catch { }
        $result.cleanup.app_pid = $appProc.Id
        $result.cleanup.app_exited = $appProc.HasExited
    }
    if ($http) { try { $http.Dispose() } catch { } }
}

$result.product_defects = $productDefects.ToArray()
$result.rounds = $roundRecords.ToArray()
if ($null -ne $probeRecord) { $result.fresh_xml_first_change_probe = $probeRecord }

$roundArray = $roundRecords.ToArray()
if ($roundArray.Count -gt 0) {
    $xmlReceiptRounds = $roundArray | Where-Object { $_.xml -and $_.xml.Contains('xml_refresh_request_to_receipt_ms') }
    $xmlVisibleRounds = $roundArray | Where-Object { $_.xml -and $_.xml.Contains('receipt_to_http_visible_ms') }
    $result.stats = [ordered]@{
        save_java_ms = Get-Stats ($roundArray | ForEach-Object { $_.method.save_java_ms })
        save_mapper_xml_ms = Get-Stats ($roundArray | ForEach-Object { if ($_.xml -and $_.xml.Contains('save_xml_ms')) { $_.xml.save_xml_ms } })
        save_url_mapper_xml_ms = Get-Stats ($roundArray | ForEach-Object { if ($_.xml -and $_.xml.Contains('url_save_xml_ms')) { $_.xml.url_save_xml_ms } })
        save_both_mapper_xml_ms = Get-Stats ($roundArray | ForEach-Object { if ($_.xml -and $_.xml.Contains('total_save_xml_ms')) { $_.xml.total_save_xml_ms } })
        javac_ms = Get-Stats ($roundArray | ForEach-Object { $_.method.javac_ms })
        redefine_ms = Get-Stats ($roundArray | ForEach-Object { $_.method.redefine_ms })
        jdi_suspend_ms = Get-Stats ($roundArray | ForEach-Object { $_.method.jdi_suspend_ms })
        jdi_redefine_call_ms = Get-Stats ($roundArray | ForEach-Object { $_.method.jdi_redefine_call_ms })
        jdi_resume_ms = Get-Stats ($roundArray | ForEach-Object { $_.method.jdi_resume_ms })
        jdi_command_to_result_ms = Get-Stats ($roundArray | ForEach-Object { $_.method.jdi_command_to_result_ms })
        method_request_visible_ms = Get-Stats ($roundArray | ForEach-Object { $_.method.request_visible_ms })
        method_total_save_to_visible_ms = Get-Stats ($roundArray | ForEach-Object { $_.method.total_save_to_visible_ms })
        refresh_request_write_ms = Get-Stats ($xmlReceiptRounds | ForEach-Object { $_.xml.refresh_request_write_ms })
        xml_refresh_request_to_receipt_ms = Get-Stats ($xmlReceiptRounds | ForEach-Object { $_.xml.xml_refresh_request_to_receipt_ms })
        xml_receipt_to_http_visible_ms = Get-Stats ($xmlVisibleRounds | ForEach-Object { $_.xml.receipt_to_http_visible_ms })
        xml_total_request_to_visible_ms = Get-Stats ($xmlVisibleRounds | ForEach-Object { $_.xml.total_request_to_visible_ms })
        agent_refresh_ms = Get-Stats ($xmlReceiptRounds | ForEach-Object { $_.xml.receipt.refresh_ms })
        agent_spring_ms = Get-Stats ($xmlReceiptRounds | ForEach-Object { $_.xml.receipt.spring_ms })
        agent_xml_ms = Get-Stats ($xmlReceiptRounds | ForEach-Object { $_.xml.receipt.xml_ms })
    }
}
$result.unmeasured = [ordered]@{
    ide_save_trigger_ms = '未测量：基准直接写文件，不经真实 IDE 保存/自动编译链路'
    ide_compile_trigger_ms = '未测量：基准直接调用本地 javac，不经 IDE 编译编排'
    echo_agent_scan_method_reload_ms = if ($ReloadMode) { '未测量：方法体重载仍走 debug-JDI；reload 模式 Agent 的 root.0 指向隔离可写测试类目录（不包含 MethodTarget.class），避免扫描与 JDI 争抢同一测试类' } else { '未测量：方法体重载走 debug-JDI，未使用 Echo Agent 轮询扫描模式' }
    mybatis_xml_parse_only_ms = '未能单独测量：Agent status 的 xml_ms 是 MyBatisXmlReloader 整体耗时（含文件读取、XML 预检、MyBatis 解析与映射替换），不拆分纯解析耗时；xml_refresh_request_to_receipt_ms 还包含 Agent 200ms 轮询等待与 SpringRefresher 整体调用'
    spring_context_refresh_only_ms = '未单独测量：与 MyBatisXmlReloader 同在一次 refresh receipt 内'
    unsupported_jar_or_complex_mapper_restart_ms = '未测量：本次基准只覆盖本地文件简单 Mapper XML；jar 内 XML 与 cache/cache-ref 复杂映射只验证显式回执/面板提示，不重启服务'
    end_to_end_ide_ms = '未测量：按要求不把本独立 JVM/HTTP 基准当作 IDE 端到端结果'
}
Write-Utf8 $resultPath ($result | ConvertTo-Json -Depth 14)

$lines = New-Object System.Collections.Generic.List[string]
$lines.Add('# bench011 基准结果摘要')
$lines.Add('')
$lines.Add("- 状态: **$($result.status)**")
if ($ReloadMode) { $lines.Add("- Agent 模式: $agentMode（root.0=$reloadRootDir，隔离目录不与 JDI 共用 MethodTarget.class）") }
$lines.Add("- Jar: $($result.jar.path) (sha256=$($result.jar.sha256))")
$lines.Add("- 范围: $($result.scope)")
$lines.Add("- Java PID: $($result.process.java_pid), HTTP: http://$($result.process.http_address), Agent session: $($result.process.agent_session)")
$lines.Add("- 方法热替换: $($result.engine.method_hot_reload)")
$lines.Add("- Spring/XML: $($result.engine.spring_and_mybatis_xml)")
$lines.Add('')
$lines.Add('## 各阶段耗时（ms）')
$lines.Add('')
$lines.Add('| 阶段 | 轮数 | min | avg | p50 | p95 | max |')
$lines.Add('| --- | ---: | ---: | ---: | ---: | ---: | ---: |')
foreach ($name in @('save_java_ms','save_mapper_xml_ms','javac_ms','redefine_ms','method_request_visible_ms','method_total_save_to_visible_ms','refresh_request_write_ms','xml_refresh_request_to_receipt_ms','xml_receipt_to_http_visible_ms','xml_total_request_to_visible_ms')) {
    $st = $result.stats[$name]
    if ($st) { $lines.Add("| $name | $($st.count) | $($st.min_ms) | $($st.avg_ms) | $($st.p50_ms) | $($st.p95_ms) | $($st.max_ms) |") }
}
$lines.Add('')
$lines.Add('## 首次 XML 修改探测')
if ($result.fresh_xml_first_change_probe) {
    $p = $result.fresh_xml_first_change_probe
    $lines.Add("- first_change_reloaded=$($p.first_change_reloaded), receipt_state=$($p.receipt.state), http_after=$($p.http_xml_after), message=$($p.receipt.message)")
} else { $lines.Add('- 无记录') }
if ($result.product_defects -and $result.product_defects.Count -gt 0) {
    $lines.Add('')
    $lines.Add('## 产品缺陷证据')
    foreach ($d in $result.product_defects) { $lines.Add("- $($d.id): $($d.summary)") }
}
if ($result.mybatis_reparse_diagnostic) {
    $lines.Add('')
    $lines.Add('## MyBatis 二次解析诊断')
    $lines.Add("- exit=$($result.mybatis_reparse_diagnostic.exit)")
    foreach ($l in $result.mybatis_reparse_diagnostic.probe_output) { $lines.Add("- $l") }
}
$lines.Add('')
$lines.Add('## 未测量项')
foreach ($k in $result.unmeasured.Keys) { $lines.Add("- $k : $($result.unmeasured[$k])") }
if ($failure) {
    $lines.Add('')
    $lines.Add("## 失败原因`n$failure")
}
Write-Utf8 $summaryPath (($lines -join "`n") + "`n")

$safeReportText = {
    param([string]$text)
    $value = [string]$text
    foreach ($secret in @($repo, $outDir, $work, $jarPath, $env:USERPROFILE, $m2, $java, $javac, $classesDir, $mapperDir, $runDir)) {
        if (![string]::IsNullOrWhiteSpace($secret)) { $value = $value -replace [regex]::Escape($secret), '<本机路径>' }
    }
    $value = $value -replace '[A-Za-z]:\\[^\s\)\]"'']+', '<本机路径>'
    return $value
}
$report = New-Object System.Collections.Generic.List[string]
$reportTitle = if ($ReloadMode) { "# bench011 基准报告（0.17.0 内置 Echo mode=reload 验证）" } else { '# bench011 基准报告（0.11.0 纠偏）' }
$report.Add($reportTitle)
$report.Add('')
$report.Add("- 状态: **$($result.status)**")
if ($ReloadMode) { $report.Add("- Agent 模式: **$agentMode**；root.0=$reloadRootDir（隔离可写测试类目录，避免与 JDI 争抢同一测试类）") }
$report.Add("- 被测 Agent Jar: $($result.jar.label)（大小 $($result.jar.size) B，SHA-256 ``$($result.jar.sha256)``）")
$report.Add("- 范围: $($result.scope)")
$report.Add("- 环境: Spring Boot $($result.environment.spring_boot)，MyBatis $($result.environment.mybatis)，MyBatis-Spring $($result.environment.mybatis_spring)，H2 $($result.environment.h2)，$((($result.environment.java -split ' ')[0..([math]::Min(2, (($result.environment.java -split ' ').Count - 1)))] -join ' ').Trim())")
$report.Add("- 方法热替换: $($result.engine.method_hot_reload)")
$report.Add("- Spring/XML: $($result.engine.spring_and_mybatis_xml)")
$report.Add('')
$report.Add('## 验收结论')
$report.Add('')
$report.Add('| 验收项 | 结果 |')
$report.Add('| --- | --- |')
$report.Add("| 标准 MyBatis-Spring file [绝对路径] 与 MyBatis file: URL 两类资源加载 | $($result.assertions.mybatis_resource_forms_file_bracket_and_file_url) |")
$report.Add("| 两类资源首次修改即被 MyBatisXmlReloader 重载 | $($result.assertions.both_paths_first_change_reloaded) |")
$report.Add("| 两类资源多轮修改后 HTTP 查询结果变化 | $($result.assertions.xml_http_value_changed_before_after) |")
$report.Add("| 多轮前后 PID / SqlSessionFactory / Configuration 不变 | $(($result.assertions.same_java_pid_http_requests -and $result.assertions.sqlsessionfactory_identity_unchanged -and $result.assertions.mybatis_configuration_identity_unchanged)) |")
$report.Add("| 无效 XML 回执失败且保留旧查询 | $(($result.assertions.invalid_xml_reported_failure_not_success -and $result.assertions.invalid_xml_keeps_old_sql)) |")
$report.Add("| 恢复有效 XML 后重试成功并换为新查询 | $($result.assertions.recovery_after_invalid_xml_reloads_new_sql) |")
$report.Add("| 方法体 debug-JDI 热替换、同 PID、HTTP 值变化 | $($result.assertions.method_hot_swap_via_jdi_redefineClasses) |")
$report.Add("| Agent 回执 PID/session 与成功日志核对 | $(($result.assertions.refresh_receipt_pid_and_session_verified -and $result.assertions.agent_log_reload_lines_verified)) |")
$report.Add('')
$report.Add('## 首次修改探测')
if ($result.fresh_xml_first_change_probe) {
    $p = $result.fresh_xml_first_change_probe
    $report.Add("- first_change_reloaded=$($p.first_change_reloaded)；request_to_receipt_ms=$($p.request_to_receipt_ms)；agent refresh/spring/xml ms=$($p.agent_refresh_ms)/$($p.agent_spring_ms)/$($p.agent_xml_ms)；http_after=$($p.http_xml_after)/$($p.url_http_xml_after)")
} else { $report.Add('- 无记录') }
$report.Add('')
$report.Add('## 每轮两类路径实际查询结果')
$report.Add('')
$report.Add('| 轮次 | file [绝对路径] 前→后 | file: URL 前→后 | PID 一致 | factory/configuration 一致 |')
$report.Add('| ---: | --- | --- | --- | --- |')
foreach ($round in $result.rounds) {
    if ($round.xml -and $round.xml.Contains('before_http_value')) {
        $pidOk = ([string]$round.xml.pid_after_http -eq [string]$result.process.java_pid)
        $idOk = ([int]$round.xml.factory_identity_after -eq [int]$round.xml.factory_identity_before) -and ([int]$round.xml.configuration_identity_after -eq [int]$round.xml.configuration_identity_before)
        $report.Add("| $($round.round) | $($round.xml.before_http_value) → $($round.xml.after_http_value) | $($round.xml.before_url_http_value) → $($round.xml.after_url_http_value) | $pidOk | $idOk |")
    } else {
        $report.Add("| $($round.round) | 失败 | 失败 | - | - |")
    }
}
$report.Add('')
$report.Add('## 无效 XML 保留与恢复')
if ($result.invalid_xml_recovery) {
    $inv = $result.invalid_xml_recovery
    $report.Add("- 无效 XML: state=$($inv.invalid_receipt_state)，reported_failure=$($inv.invalid_reported_failure)，keeps_old_query=$($inv.invalid_keeps_old_query)，identity_kept=$($inv.invalid_identity_kept)，request_to_receipt_ms=$($inv.invalid_request_to_receipt_ms)")
    $report.Add("- 恢复有效 XML: state=$($inv.recovery_receipt_state)，reloaded=$($inv.recovery_reloaded)，identity_kept=$($inv.recovery_identity_kept)，url_unchanged=$($inv.recovery_url_unchanged)，request_to_receipt_ms=$($inv.recovery_request_to_receipt_ms)，receipt_to_http_visible_ms=$($inv.recovery_receipt_to_http_visible_ms)")
} else { $report.Add('- 无记录') }
$report.Add('')
$report.Add('## 分段耗时（毫秒）')
$report.Add('')
$report.Add('| 阶段 | 轮数 | min | avg | p50 | p95 | max |')
$report.Add('| --- | ---: | ---: | ---: | ---: | ---: | ---: |')
foreach ($name in @('save_java_ms','save_mapper_xml_ms','save_url_mapper_xml_ms','save_both_mapper_xml_ms','javac_ms','redefine_ms','method_request_visible_ms','method_total_save_to_visible_ms','refresh_request_write_ms','xml_refresh_request_to_receipt_ms','xml_receipt_to_http_visible_ms','xml_total_request_to_visible_ms','agent_refresh_ms','agent_spring_ms','agent_xml_ms')) {
    $st = $result.stats[$name]
    if ($st) { $report.Add("| $name | $($st.count) | $($st.min_ms) | $($st.avg_ms) | $($st.p50_ms) | $($st.p95_ms) | $($st.max_ms) |") }
}
$report.Add('')
$report.Add('## 未测量项')
foreach ($k in $result.unmeasured.Keys) { $report.Add("- $k：$($result.unmeasured[$k])") }
$report.Add('')
$report.Add('## 限制')
$report.Add('- 本基准为独立临时 JVM + 真实 Spring Boot/MyBatis/H2 + HTTP，不经过真实 OpenIDEA 保存/编译触发链路。')
if ($ReloadMode) { $report.Add('- 本次使用 Agent mode=reload；root.0 指向隔离空目录，方法体仍由 debug-JDI 重定义，避免 Agent 扫描与 JDI 同时处理 MethodTarget.class。') }
$report.Add('- 仅验证本地文件简单 Mapper XML；jar 内 XML 与含 cache/cache-ref 的复杂映射会回执 restart_required 并在面板提示需要重启，本次未实际执行重启流程。')
$report.Add('- 插件包未签名，未在真实 OpenIDEA 会话安装联调。')
if ($failure) {
    $report.Add('')
    $report.Add("## 失败原因`n$(& $safeReportText $failure)")
}
if ($result.product_defects -and $result.product_defects.Count -gt 0) {
    $report.Add('')
    $report.Add('## 产品缺陷')
    foreach ($d in $result.product_defects) { $report.Add("- $($d.id): $(& $safeReportText $d.summary)") }
}
Write-Utf8 $reportPath (($report -join "`n") + "`n")

Write-Output "BENCH011_STATUS=$($result.status)"
Write-Output "BENCH011_JAR=$($result.jar.path) SHA256=$($result.jar.sha256)"
Write-Output "BENCH011_RESULT=$resultPath"
Write-Output "BENCH011_SUMMARY=$summaryPath"
Write-Output "BENCH011_REPORT=$reportPath"
if ($failure) { throw "bench011 failed: $failure" }
if ($result.status -ne 'passed') { throw "bench011 completed with status $($result.status); see $resultPath" }
