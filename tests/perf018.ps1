param(
    [string]$Jar = '',
    [string]$OutputDir = '',
    [int]$Rounds = 3
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$repo = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($Jar)) { $Jar = Join-Path $repo 'release\echo-agent-0.18.1.jar' }
$jarPath = (Resolve-Path -LiteralPath $Jar).Path
$jarSlash = $jarPath -replace '\\', '/'
if ([string]::IsNullOrWhiteSpace($OutputDir)) {
    $stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
    do {
        $suffix = [guid]::NewGuid().ToString('N').Substring(0, 8)
        $outDir = Join-Path $repo "target\perf018\run-$stamp-$suffix"
    } while (Test-Path -LiteralPath $outDir)
} else {
    $outDir = [IO.Path]::GetFullPath($OutputDir)
    if (Test-Path -LiteralPath $outDir) {
        if (!(Test-Path -LiteralPath $outDir -PathType Container)) { throw "OutputDir exists and is not a directory: $outDir" }
        if (@(Get-ChildItem -LiteralPath $outDir -Force -ErrorAction Stop).Count -gt 0) {
            throw "OutputDir already exists and is not empty: $outDir. Refusing to delete existing files; pass a new or empty directory."
        }
    }
}
New-Item -ItemType Directory -Force -Path $outDir | Out-Null
$utf8 = New-Object Text.UTF8Encoding($false)
$script:failures = New-Object System.Collections.Generic.List[string]

function Write-Utf8([string]$path, [string]$text) {
    $dir = Split-Path -Parent $path
    if ($dir -and !(Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    [IO.File]::WriteAllText($path, $text, $utf8)
}
function Quote-Arg([string]$value) {
    if ($value -match '[\s"]') { return '"' + ($value -replace '"', '\"') + '"' }
    return $value
}
function Quote-Argfile([string]$value) {
    $v = ($value -replace '\\', '/')
    if ($v -match '[\s"''#]') { return '"' + ($v -replace '"', '\"') + '"' }
    return $v
}
function Read-JsonFile([string]$path) {
    if (!(Test-Path -LiteralPath $path)) { return $null }
    try { return Get-Content -LiteralPath $path -Raw -ErrorAction Stop | ConvertFrom-Json } catch { return $null }
}
function Convert-CompilerResult([string]$line, [long]$seq) {
    $match = [regex]::Match($line, '^@@ECHO-JAVAC-RESULT@@\s+(\{.*\})$')
    if (!$match.Success) { throw "Unexpected compiler response: $line" }
    try { $result = $match.Groups[1].Value | ConvertFrom-Json -ErrorAction Stop } catch { throw "Unexpected compiler response: $line" }
    if ([long]$result.seq -ne $seq) { throw "Response seq mismatch: expected $seq got $($result.seq)" }
    return $result
}
function Wait-Condition([scriptblock]$predicate, [string]$what, [int]$timeoutMs = 20000, [int]$intervalMs = 10) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (& $predicate) { return }
        Start-Sleep -Milliseconds $intervalMs
    }
    throw "Timed out waiting for $what"
}
function Wait-Status([string]$path, [scriptblock]$predicate, [string]$what, [int]$timeoutMs = 20000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        $s = Read-JsonFile $path
        if ($s -ne $null -and (& $predicate $s)) { return $s }
        Start-Sleep -Milliseconds 10
    }
    $content = if (Test-Path -LiteralPath $path) { Get-Content -LiteralPath $path -Raw } else { '<missing>' }
    throw "Timed out waiting for $what. Status: $content"
}
function Wait-Text([string]$path, [string]$pattern, [string]$what, [int]$timeoutMs = 20000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (Test-Path -LiteralPath $path) {
            try {
                $text = Get-Content -LiteralPath $path -Raw -ErrorAction Stop
                if ($text -match $pattern) { return $text }
            } catch { }
        }
        Start-Sleep -Milliseconds 10
    }
    $content = if (Test-Path -LiteralPath $path) { Get-Content -LiteralPath $path -Raw } else { '<missing>' }
    throw "Timed out waiting for $what. Content tail: $($content.Substring([math]::Max(0, $content.Length - 1000)))"
}
function Get-Stats($values) {
    $arr = @($values | ForEach-Object { [double]$_ } | Sort-Object)
    if ($arr.Count -eq 0) { return $null }
    $avg = ($arr | Measure-Object -Average).Average
    return [ordered]@{
        count = $arr.Count
        min_ms = [math]::Round($arr[0], 1)
        avg_ms = [math]::Round($avg, 1)
        max_ms = [math]::Round($arr[$arr.Count - 1], 1)
        rounds_ms = @($values | ForEach-Object { [math]::Round([double]$_, 1) })
    }
}
function Find-Jdk17 {
    $candidates = New-Object System.Collections.Generic.List[string]
    if ($env:JDK17_HOME) { $candidates.Add($env:JDK17_HOME) }
    if ($env:JAVA_HOME) { $candidates.Add($env:JAVA_HOME) }
    try {
        $cmd = Get-Command java -ErrorAction SilentlyContinue
        if ($cmd) {
            $bin = Split-Path -Parent $cmd.Source
            $candidates.Add((Split-Path -Parent $bin))
        }
    } catch { }
    foreach ($root in @('D:\dev\Jdk17', 'C:\Program Files\Java', 'C:\Program Files\Eclipse Adoptium', 'C:\Program Files\Microsoft', 'C:\Program Files\Zulu')) {
        if (Test-Path -LiteralPath $root) {
            if ($root -match 'Jdk17|jdk-17|jdk17') { $candidates.Add($root) }
            Get-ChildItem -LiteralPath $root -Directory -ErrorAction SilentlyContinue | Where-Object { $_.Name -match '17' } | ForEach-Object { $candidates.Add($_.FullName) }
        }
    }
    foreach ($homeDir in $candidates) {
        if ([string]::IsNullOrWhiteSpace($homeDir)) { continue }
        $java = Join-Path $homeDir 'bin\java.exe'
        $javac = Join-Path $homeDir 'bin\javac.exe'
        if (!(Test-Path -LiteralPath $java) -or !(Test-Path -LiteralPath $javac)) { continue }
        $version = (& $java -version 2>&1 | Select-Object -First 1)
        if ([string]$version -match '"17\.') { return @{ home = $homeDir; java = $java; javac = $javac; version = [string]$version } }
    }
    throw 'JDK 17 not found; set JDK17_HOME to an independent JDK 17'
}
$jdk = Find-Jdk17
$java = $jdk.java
$javac = $jdk.javac

# ---------------------------------------------------------------------------
# 1) 独立 JDK17 常驻 EchoCompiler：冷/热多轮、注解处理、编译失败与修正恢复
# ---------------------------------------------------------------------------
$residentSection = [ordered]@{ passed = $false }
$server = $null
try {
    if ($Rounds -lt 2) { throw "Rounds must be >= 2, got $Rounds" }
    $work = Join-Path $outDir 'resident-javac'
    $psrc = Join-Path $work 'processor-src\demo'
    $pclasses = Join-Path $work 'processor-classes'
    $ssrc = Join-Path $work 'sample-src\demo'
    $out = Join-Path $work 'classes'
    New-Item -ItemType Directory -Force -Path $psrc, $pclasses, $ssrc, $out | Out-Null
    Write-Utf8 (Join-Path $psrc 'Mark.java') @"
package demo;
import java.lang.annotation.*;
@Retention(RetentionPolicy.SOURCE)
@Target(ElementType.TYPE)
public @interface Mark {}
"@
    Write-Utf8 (Join-Path $psrc 'MarkProcessor.java') @"
package demo;
import javax.annotation.processing.*;
import javax.lang.model.SourceVersion;
import javax.lang.model.element.TypeElement;
import java.io.Writer;
import java.util.Set;
@SupportedAnnotationTypes("demo.Mark")
@SupportedSourceVersion(SourceVersion.RELEASE_8)
public class MarkProcessor extends AbstractProcessor {
    @Override public boolean process(Set<? extends TypeElement> annotations, RoundEnvironment roundEnv) {
        if (annotations.isEmpty()) return false;
        try (Writer w = processingEnv.getFiler().createSourceFile("demo.GeneratedByProcessor").openWriter()) {
            w.write("package demo; public class GeneratedByProcessor { public static int value() { return 7; } }");
        } catch (Exception e) { throw new RuntimeException(e); }
        return true;
    }
}
"@
    & $javac --release 8 -encoding UTF-8 -d $pclasses (Join-Path $psrc 'Mark.java') (Join-Path $psrc 'MarkProcessor.java')
    if ($LASTEXITCODE -ne 0) { throw 'processor compile failed' }
    Write-Utf8 (Join-Path $work 'processor-classes\META-INF\services\javax.annotation.processing.Processor') "demo.MarkProcessor`n"
    $sample = Join-Path $ssrc 'Sample.java'
    $argfile = Join-Path $work 'javac.argfile'
    $methods = (0..19 | ForEach-Object { "    static int m$_() { return $_ * 3 + 1; }" }) -join "`n"
    $expr = (0..19 | ForEach-Object { "m$_()" }) -join ' + '
    $writeSample = {
        param([int]$value, [bool]$broken = $false)
        if ($broken) {
            Write-Utf8 $sample @"
package demo;
@Mark
public class Sample {
$methods
    public static int sum() { return $value }
    public static void main(String[] args) { System.out.println(sum() + ":" + GeneratedByProcessor.value()); }
}
"@
        } else {
            Write-Utf8 $sample @"
package demo;
@Mark
public class Sample {
$methods
    public static int sum() { return $expr + $value; }
    public static void main(String[] args) { System.out.println(sum() + ":" + GeneratedByProcessor.value()); }
}
"@
        }
    }
    $procPath = ($pclasses -replace '\\', '/')
    $outPath = ($out -replace '\\', '/')
    $argText = "-nowarn`n-encoding`nUTF-8`n-cp`n$procPath`n-processorpath`n$procPath`n-processor`ndemo.MarkProcessor`n-d`n$outPath`n$($sample -replace '\\', '/')`n"
    $psi = New-Object Diagnostics.ProcessStartInfo
    $psi.FileName = $java
    $psi.Arguments = "-XX:TieredStopAtLevel=1 -XX:+UseSerialGC -Xshare:auto -XX:-UsePerfData -cp `"$jarSlash`" dev.echo.agent.EchoCompiler"
    $psi.WorkingDirectory = $work
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.StandardOutputEncoding = $utf8
    $psi.StandardErrorEncoding = $utf8
    $server = [Diagnostics.Process]::Start($psi)
    $pidServer = $server.Id
    $startWatch = [Diagnostics.Stopwatch]::StartNew()
    $ready = $server.StandardOutput.ReadLine()
    $startWatch.Stop()
    if ($ready -ne '@@ECHO-JAVAC-READY@@') { throw "EchoCompiler not ready: $ready" }
    $coldStartMs = [math]::Round($startWatch.Elapsed.TotalMilliseconds, 1)
    $sendCompile = {
        param([long]$seq)
        Write-Utf8 $argfile $argText
        $sw = [Diagnostics.Stopwatch]::StartNew()
        $server.StandardInput.WriteLine("$seq`t$($argfile -replace '\\', '/')")
        $server.StandardInput.Flush()
        $line = $server.StandardOutput.ReadLine()
        $sw.Stop()
        $parsed = Convert-CompilerResult $line $seq
        $javacMs = if ($null -ne $parsed.PSObject.Properties['javac_ms']) { [int]$parsed.javac_ms } else { $null }
        $reused = if ($null -ne $parsed.PSObject.Properties['reused']) { [bool]$parsed.reused } else { $null }
        return @{ exit = [int]$parsed.exit; ms = [math]::Round($sw.Elapsed.TotalMilliseconds, 1); javac_ms = $javacMs; reused = $reused }
    }
    $roundTimes = New-Object System.Collections.Generic.List[double]
    $seq = 0
    for ($r = 1; $r -le $Rounds; $r++) {
        & $writeSample ($r * 100)
        $seq++
        $res = & $sendCompile $seq
        if ($res.exit -ne 0) { throw "resident compile round $r failed exit=$($res.exit)" }
        if (!(Test-Path -LiteralPath (Join-Path $out 'demo\Sample.class'))) { throw "round $r missing Sample.class" }
        if (!(Test-Path -LiteralPath (Join-Path $out 'demo\GeneratedByProcessor.class'))) { throw "round $r annotation processor did not run" }
        if ($server.HasExited) { throw 'resident compiler exited during warm rounds' }
        if ($server.Id -ne $pidServer) { throw 'resident compiler PID changed' }
        $roundTimes.Add($res.ms)
    }
    $expectedSum = (0..19 | ForEach-Object { $_ * 3 + 1 } | Measure-Object -Sum).Sum + $Rounds * 100
    $runOut = & $java -cp $out demo.Sample 2>&1
    if ([string]$runOut -ne "$expectedSum`:7") { throw "warm compiled output mismatch: $runOut" }
    # 真实编译错误：非零退出，不报成功；修正后同一进程继续成功，不循环重启。
    & $writeSample 0 $true
    $seq++
    $failed = & $sendCompile $seq
    if ($failed.exit -eq 0) { throw 'broken source must not report success' }
    if ($server.HasExited) { throw 'resident compiler exited after compile failure' }
    $fixedValue = $Rounds * 100 + 55
    & $writeSample $fixedValue
    $seq++
    $recovered = & $sendCompile $seq
    if ($recovered.exit -ne 0) { throw "recovery compile failed exit=$($recovered.exit)" }
    if ($server.Id -ne $pidServer) { throw 'resident compiler PID changed after recovery' }
    if (!(Test-Path -LiteralPath (Join-Path $out 'demo\GeneratedByProcessor.class'))) { throw 'recovery lost annotation processor output' }
    $recoveredSum = (0..19 | ForEach-Object { $_ * 3 + 1 } | Measure-Object -Sum).Sum + $fixedValue
    $runOut2 = & $java -cp $out demo.Sample 2>&1
    if ([string]$runOut2 -ne "$recoveredSum`:7") { throw "recovered compiled output mismatch: $runOut2" }
    $server.StandardInput.Close()
    if (!$server.WaitForExit(10000)) { throw 'resident compiler did not exit after stdin close' }
    $stderrText = $server.StandardError.ReadToEnd()
    $residentSection = [ordered]@{
        passed = $true
        jdk_java = $java
        cold_start_ms = $coldStartMs
        cold_start_note = 'process start to @@ECHO-JAVAC-READY@@'
        warm = Get-Stats $roundTimes
        same_pid = $pidServer
        annotation_processing_enabled = $true
        failure_exit = $failed.exit
        failure_ms = $failed.ms
        recovery_exit = $recovered.exit
        recovery_ms = $recovered.ms
        stderr_bytes_on_failure = $stderrText.Length
        sample_output_first = [string]$runOut
        sample_output_recovered = [string]$runOut2
    }
} catch {
    $errMsg = "$($_.Exception.Message) (line $($_.InvocationInfo.ScriptLineNumber))"
    $script:failures.Add("resident-javac: $errMsg")
    $residentSection = [ordered]@{ passed = $false; error = $errMsg }
    if ($server -and !$server.HasExited) { try { $server.Kill() } catch { } }
}

# ---------------------------------------------------------------------------
# 1b) 含空格绝对路径 + 不同 cwd：绝对 -d/源码/classpath 正确引用，目标 class 更新且 cwd 无误写
# ---------------------------------------------------------------------------
$spaceSection = [ordered]@{ passed = $false }
$spaceServer = $null
try {
    $spaceRoot = Join-Path $outDir 'space path project'
    $spaceSrc = Join-Path $spaceRoot 'source dir\demo'
    $spaceOut = Join-Path $spaceRoot 'classes output'
    $spaceCp = Join-Path $spaceRoot 'class path dir'
    $spaceWrong = Join-Path $spaceRoot 'wrong cwd'
    $spaceArgDir = Join-Path $spaceRoot 'arg files'
    New-Item -ItemType Directory -Force -Path $spaceSrc, $spaceOut, $spaceCp, $spaceWrong, $spaceArgDir, (Join-Path $spaceOut 'demo') | Out-Null
    $spaceSample = Join-Path $spaceSrc 'Spaced.java'
    Write-Utf8 $spaceSample @"
package demo;
public class Spaced {
    public static int value() { return 1; }
}
"@
    $spaceClass = Join-Path $spaceOut 'demo\Spaced.class'
    [IO.File]::WriteAllBytes($spaceClass, [Text.Encoding]::ASCII.GetBytes('OLD'))
    $oldTime = [datetime]::SpecifyKind([datetime]'2020-01-01T00:00:00', [DateTimeKind]::Utc)
    (Get-Item -LiteralPath $spaceClass).LastWriteTimeUtc = $oldTime
    $spaceArgfile = Join-Path $spaceArgDir 'javac.argfile'
    $spaceArgText = "-nowarn`n-encoding`nUTF-8`n-cp`n$(Quote-Argfile $spaceCp)`n-d`n$(Quote-Argfile $spaceOut)`n$(Quote-Argfile $spaceSample)`n"
    $psi = New-Object Diagnostics.ProcessStartInfo
    $psi.FileName = $java
    $psi.Arguments = "-XX:TieredStopAtLevel=1 -XX:+UseSerialGC -Xshare:auto -XX:-UsePerfData -cp `"$jarSlash`" dev.echo.agent.EchoCompiler"
    $psi.WorkingDirectory = $spaceWrong
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.StandardOutputEncoding = $utf8
    $psi.StandardErrorEncoding = $utf8
    $spaceServer = [Diagnostics.Process]::Start($psi)
    $spaceReady = $spaceServer.StandardOutput.ReadLine()
    if ($spaceReady -ne '@@ECHO-JAVAC-READY@@') { throw "EchoCompiler not ready: $spaceReady" }
    $sendSpace = {
        param([long]$seq)
        Write-Utf8 $spaceArgfile $spaceArgText
        $spaceServer.StandardInput.WriteLine("$seq`t$($spaceArgfile -replace '\\', '/')")
        $spaceServer.StandardInput.Flush()
        $line = $spaceServer.StandardOutput.ReadLine()
        return [int](Convert-CompilerResult $line $seq).exit
    }
    if ((& $sendSpace 1) -ne 0) { throw 'spaced path compile failed' }
    $firstTime = (Get-Item -LiteralPath $spaceClass).LastWriteTimeUtc
    if ($firstTime -le $oldTime) { throw "target class timestamp was not updated: $firstTime <= $oldTime" }
    $firstBytes = [IO.File]::ReadAllBytes($spaceClass)
    if ($firstBytes.Length -le 3 -or [Text.Encoding]::ASCII.GetString($firstBytes, 0, 3) -eq 'OLD') { throw 'old pre-existing class was not replaced' }
    $wrongClasses = @(Get-ChildItem -LiteralPath $spaceWrong -Recurse -Filter '*.class' -ErrorAction SilentlyContinue)
    if ($wrongClasses.Count -ne 0) { throw "class written under wrong cwd: $($wrongClasses.FullName -join ', ')" }
    # 相同字节重新写出也必须更新时间戳（不以字节相同误判旧产物）。
    $rewriteOld = [datetime]::SpecifyKind([datetime]'2021-01-01T00:00:00', [DateTimeKind]::Utc)
    (Get-Item -LiteralPath $spaceClass).LastWriteTimeUtc = $rewriteOld
    if ((& $sendSpace 2) -ne 0) { throw 'same-byte rewrite compile failed' }
    $rewriteTime = (Get-Item -LiteralPath $spaceClass).LastWriteTimeUtc
    if ($rewriteTime -le $rewriteOld) { throw "same-byte rewrite did not update timestamp: $rewriteTime <= $rewriteOld" }
    $rewriteBytes = [IO.File]::ReadAllBytes($spaceClass)
    if ($rewriteBytes.Length -ne $firstBytes.Length) { throw 'same-byte rewrite changed class size unexpectedly' }
    for ($i = 0; $i -lt $firstBytes.Length; $i++) {
        if ($rewriteBytes[$i] -ne $firstBytes[$i]) { throw 'same-byte rewrite changed class content unexpectedly' }
    }
    $wrongClassesAfter = @(Get-ChildItem -LiteralPath $spaceWrong -Recurse -Filter '*.class' -ErrorAction SilentlyContinue)
    if ($wrongClassesAfter.Count -ne 0) { throw "class written under wrong cwd after rewrite: $($wrongClassesAfter.FullName -join ', ')" }
    $spaceServer.StandardInput.Close()
    if (!$spaceServer.WaitForExit(10000)) { throw 'space compiler did not exit after stdin close' }
    $spaceStderr = $spaceServer.StandardError.ReadToEnd()
    $spaceSection = [ordered]@{
        passed = $true
        cwd = $spaceWrong
        target_class = $spaceClass
        target_updated = $true
        same_bytes_rewrite_updated = $true
        wrong_cwd_class_count = $wrongClassesAfter.Count
        stderr_bytes = $spaceStderr.Length
    }
} catch {
    $errMsg = "$($_.Exception.Message) (line $($_.InvocationInfo.ScriptLineNumber))"
    $script:failures.Add("space-cwd: $errMsg")
    $spaceSection = [ordered]@{ passed = $false; error = $errMsg }
    if ($spaceServer -and !$spaceServer.HasExited) { try { $spaceServer.Kill() } catch { } }
}

function Write-AppSource([string]$path, [int]$value) {
    Write-Utf8 $path @"
public class Main {
    static int value() { return $value; }
    static class Inner { static int extra() { return $value * 10; } }
    public static void main(String[] args) throws Exception {
        java.nio.file.Path stop = java.nio.file.Paths.get(args[0]);
        while (!java.nio.file.Files.exists(stop)) {
            System.out.println("VALUE=" + value() + ";EXTRA=" + Inner.extra());
            System.out.flush();
            Thread.sleep(60);
        }
    }
}
"@
}

# ---------------------------------------------------------------------------
# 2) 真实 Agent reload（WatchService 定向加速）：同 PID 多轮方法替换、内部类、
#    刷新回执独立、新目录发现与冲突保护
# ---------------------------------------------------------------------------
$agentSection = [ordered]@{ passed = $false }
$proc = $null
try {
    $work = Join-Path $outDir 'agent-watch'
    $src = Join-Path $work 'src'
    $classes = Join-Path $work 'classes'
    New-Item -ItemType Directory -Force -Path $src, $classes, (Join-Path $work '.echo-agent') | Out-Null
    Write-AppSource (Join-Path $src 'Main.java') 1
    & $javac -encoding UTF-8 -d $classes (Join-Path $src 'Main.java')
    if ($LASTEXITCODE -ne 0) { throw 'agent fixture v1 compile failed' }
    $config = Join-Path $work '.echo-agent/agent.properties'
    Write-Utf8 $config "mode=reload`nroot.0=$(($classes -replace '\\', '/'))`n"
    $statusPath = Join-Path $work '.echo-agent/status.json'
    $requestPath = Join-Path $work '.echo-agent/refresh-request.json'
    $stopPath = Join-Path $work 'stop.flag'
    $stdout = Join-Path $work 'app.out.log'
    $stderr = Join-Path $work 'app.err.log'
    $agentArg = "-javaagent:$jarSlash=$($config -replace '\\', '/')"
    $proc = Start-Process -FilePath $java -ArgumentList (@($agentArg, '-cp', $classes, 'Main', $stopPath) | ForEach-Object { Quote-Arg $_ }) `
        -WorkingDirectory $work -RedirectStandardOutput $stdout -RedirectStandardError $stderr -PassThru -WindowStyle Hidden
    $ready = Wait-Status $statusPath { param($s) $s.mode -eq 'reload' -and $s.state -eq 'ready' } 'agent ready'
    $session = [string]$ready.session
    $pidAgent = [string]$ready.pid
    $null = Wait-Text $stdout 'VALUE=1;EXTRA=10' 'initial Java output'
    $reloadLatencies = New-Object System.Collections.Generic.List[double]
    $lastReloadCount = 0
    for ($r = 2; $r -le $Rounds + 1; $r++) {
        Write-AppSource (Join-Path $src 'Main.java') $r
        & $javac -encoding UTF-8 -d $classes (Join-Path $src 'Main.java')
        if ($LASTEXITCODE -ne 0) { throw "agent fixture v$r compile failed" }
        $sw = [Diagnostics.Stopwatch]::StartNew()
        $null = Wait-Status $statusPath {
            param($s)
            [int]$s.reload_count -ge $lastReloadCount + 2 -and [string]$s.class -match 'Main' -and [string]$s.pid -eq $pidAgent
        } "agent reload round $r" 5000
        $null = Wait-Text $stdout "VALUE=$r;EXTRA=$($r * 10)" "Java output round $r" 5000
        $sw.Stop()
        $reloadLatencies.Add([math]::Round($sw.Elapsed.TotalMilliseconds, 1))
        $status = Read-JsonFile $statusPath
        $lastReloadCount = [int]$status.reload_count
        if ([string]$status.pid -ne $pidAgent) { throw "PID changed during reload round $r" }
    }
    # 刷新请求独立于类定向扫描，回执字段保留。
    $seq = 2001
    Write-Utf8 $requestPath (ConvertTo-Json @{ target = $session; seq = $seq; kind = 'auto-mapper' } -Compress)
    $refreshed = Wait-Status $statusPath { param($s) [string]$s.request_target -eq $session -and [int]$s.request_seq -eq $seq } 'refresh receipt'
    if ([string]$refreshed.session -ne $session) { throw 'refresh receipt session mismatch' }
    # 新目录（未加载类）必须被 WatchService 快速发现，而不是等待低频全扫描兜底。
    $newSrc = Join-Path $src 'newpkg\Dummy.java'
    Write-Utf8 $newSrc 'package newpkg; public class Dummy { static int v() { return 1; } }'
    $swNew = [Diagnostics.Stopwatch]::StartNew()
    & $javac -encoding UTF-8 -d $classes $newSrc
    if ($LASTEXITCODE -ne 0) { throw 'new dir class compile failed' }
    $newDirStatus = Wait-Status $statusPath { param($s) [string]$s.class -match 'newpkg\.Dummy' } 'new directory class discovery' 4000
    $swNew.Stop()
    if ([string]$newDirStatus.pid -ne $pidAgent) { throw 'PID changed on new directory detection' }
    if ([string]$newDirStatus.state -eq 'reloaded') { throw 'not loaded new class must not report reloaded' }
    # 服务未被自动停止，仍持续输出。
    $null = Wait-Text $stdout "VALUE=$($Rounds + 1);EXTRA=$(( $Rounds + 1 ) * 10)" 'still running after new dir'
    Write-Utf8 $stopPath 'stop'
    if (!$proc.WaitForExit(10000)) { try { $proc.Kill() } catch { } }
    $appOut = if (Test-Path -LiteralPath $stdout) { [string](Get-Content -LiteralPath $stdout -Raw) } else { '' }
    $appErr = if (Test-Path -LiteralPath $stderr) { [string](Get-Content -LiteralPath $stderr -Raw) } else { '' }
    if ($appErr -and $appErr.Trim() -ne '') { throw "agent app stderr not empty: $appErr" }
    if ($appOut -notmatch 'VALUE=') { throw 'agent app produced no value output' }
    $agentSection = [ordered]@{
        passed = $true
        pid = $pidAgent
        session = $session
        rounds = $Rounds
        reload_latencies = Get-Stats $reloadLatencies
        inner_class_reloaded = $true
        refresh_request_seq = $seq
        new_directory_discovery_ms = [math]::Round($swNew.Elapsed.TotalMilliseconds, 1)
        new_directory_state = [string]$newDirStatus.state
        reload_count = $lastReloadCount
        stopped_by_agent = $false
    }
} catch {
    $errMsg = "$($_.Exception.Message) (line $($_.InvocationInfo.ScriptLineNumber))"
    $script:failures.Add("agent-watch: $errMsg")
    $agentSection = [ordered]@{ passed = $false; error = $errMsg }
    try { if ($proc -and !$proc.HasExited) { $proc.Kill() } } catch { }
}

# ---------------------------------------------------------------------------
# 3) 真实 Agent 重名冲突保护：多输出根同名类 -> restart_required，不重定义、不停服
# ---------------------------------------------------------------------------
$conflictSection = [ordered]@{ passed = $false }
$procC = $null
try {
    $work = Join-Path $outDir 'agent-conflict'
    $src = Join-Path $work 'src'
    $r1 = Join-Path $work 'classes1'
    $r2 = Join-Path $work 'classes2'
    New-Item -ItemType Directory -Force -Path $src, $r1, $r2, (Join-Path $work '.echo-agent') | Out-Null
    Write-AppSource (Join-Path $src 'Main.java') 1
    & $javac -encoding UTF-8 -d $r1 (Join-Path $src 'Main.java')
    & $javac -encoding UTF-8 -d $r2 (Join-Path $src 'Main.java')
    if ($LASTEXITCODE -ne 0) { throw 'conflict fixture compile failed' }
    $config = Join-Path $work '.echo-agent/agent.properties'
    Write-Utf8 $config "mode=reload`nroot.0=$(($r1 -replace '\\', '/'))`nroot.1=$(($r2 -replace '\\', '/'))`n"
    $statusPath = Join-Path $work '.echo-agent/status.json'
    $stopPath = Join-Path $work 'stop.flag'
    $stdout = Join-Path $work 'app.out.log'
    $stderr = Join-Path $work 'app.err.log'
    $agentArg = "-javaagent:$jarSlash=$($config -replace '\\', '/')"
    $procC = Start-Process -FilePath $java -ArgumentList (@($agentArg, '-cp', $r1, 'Main', $stopPath) | ForEach-Object { Quote-Arg $_ }) `
        -WorkingDirectory $work -RedirectStandardOutput $stdout -RedirectStandardError $stderr -PassThru -WindowStyle Hidden
    $readyC = Wait-Status $statusPath { param($s) $s.mode -eq 'reload' -and $s.state -eq 'ready' } 'conflict agent ready'
    $pidC = [string]$readyC.pid
    $null = Wait-Text $stdout 'VALUE=1;EXTRA=10' 'conflict initial output'
    $conflictOutLen = [string](Get-Content -LiteralPath $stdout -Raw).Length
    Write-AppSource (Join-Path $src 'Main.java') 2
    & $javac -encoding UTF-8 -d $r2 (Join-Path $src 'Main.java')
    if ($LASTEXITCODE -ne 0) { throw 'conflict v2 compile failed' }
    # 单条回执的 message 是具体原因，批次回执的 message 只是摘要；两种情况都必须落到
    # failures 中 Main 与 Main$Inner 各自的 duplicate class name 原因，不能只看批次摘要。
    $conflict = Wait-Status $statusPath {
        param($s)
        if ([string]$s.state -ne 'restart_required') { return $false }
        if ($null -eq $s.failures) { return $false }
        $names = @($s.failures.PSObject.Properties.Name)
        if ($names -notcontains 'Main' -or $names -notcontains 'Main$Inner') { return $false }
        return ([string]$s.failures.Main -match 'duplicate class name') -and ([string]$s.failures.'Main$Inner' -match 'duplicate class name')
    } 'duplicate class conflict' 4000
    if ([string]$conflict.pid -ne $pidC) { throw 'conflict changed PID' }
    if ($procC.HasExited) { throw 'conflict app exited' }
    Wait-Condition {
        if ($procC.HasExited) { return $false }
        try {
            $text = [string](Get-Content -LiteralPath $stdout -Raw -ErrorAction Stop)
            return ($text.Length -gt $conflictOutLen) -and ($text -match 'VALUE=1;EXTRA=10')
        } catch { return $false }
    } 'conflict app still running' 4000
    Write-Utf8 $stopPath 'stop'
    if (!$procC.WaitForExit(10000)) { try { $procC.Kill() } catch { } }
    $conflictSection = [ordered]@{
        passed = $true
        pid = $pidC
        state = [string]$conflict.state
        message = [string]$conflict.message
        main_reason = [string]$conflict.failures.Main
        inner_reason = [string]$conflict.failures.'Main$Inner'
        service_stopped = $false
    }
} catch {
    $errMsg = "$($_.Exception.Message) (line $($_.InvocationInfo.ScriptLineNumber))"
    $script:failures.Add("agent-conflict: $errMsg")
    $conflictSection = [ordered]@{ passed = $false; error = $errMsg }
    try { if ($procC -and !$procC.HasExited) { $procC.Kill() } } catch { }
}

# ---------------------------------------------------------------------------
# 4) 报告
# ---------------------------------------------------------------------------
$sha = (Get-FileHash -LiteralPath $jarPath -Algorithm SHA256).Hash.ToLowerInvariant()
$javaVersion = (& $java -version 2>&1 | Select-Object -First 1)
$result = [ordered]@{
    generated_at = (Get-Date).ToString('o')
    jar = $jarPath
    jar_sha256 = $sha
    jdk_java = $java
    java = [string]$javaVersion
    resident_javac = $residentSection
    space_cwd = $spaceSection
    agent_watch = $agentSection
    agent_conflict = $conflictSection
    failures = @($script:failures)
    passed = ($script:failures.Count -eq 0)
}
Write-Utf8 (Join-Path $outDir 'result.json') (ConvertTo-Json $result -Depth 10)
$report = New-Object System.Text.StringBuilder
[void]$report.AppendLine('# Echo Hot Reload 0.18.1 perf018 报告')
[void]$report.AppendLine('')
[void]$report.AppendLine("- JAR：$jarPath")
[void]$report.AppendLine("- JAR SHA256：$sha")
[void]$report.AppendLine("- JDK17：$java（$javaVersion）")
[void]$report.AppendLine("- 结果：$(if ($script:failures.Count -eq 0) { 'passed' } else { 'failed' })")
[void]$report.AppendLine('')
[void]$report.AppendLine('## 1) 独立 JDK17 常驻增量 javac')
[void]$report.AppendLine('')
if ($residentSection.passed) {
    [void]$report.AppendLine("- 冷启动（进程启动到 READY）：$($residentSection.cold_start_ms) ms；同一 PID=$($residentSection.same_pid)。")
    [void]$report.AppendLine("- 热编译 $($residentSection.warm.count) 轮：$(@($residentSection.warm.rounds_ms) -join ', ') ms；avg=$($residentSection.warm.avg_ms)ms，min=$($residentSection.warm.min_ms)ms。")
    [void]$report.AppendLine("- 注解处理：实际运行 demo.MarkProcessor 并生成 GeneratedByProcessor.class（未传 -proc:none）。")
    [void]$report.AppendLine("- 编译失败：exit=$($residentSection.failure_exit)（非零，不报成功）；修正后同一进程恢复 exit=$($residentSection.recovery_exit)，耗时 $($residentSection.recovery_ms)ms。")
    [void]$report.AppendLine("- 运行样例输出：首次 $($residentSection.sample_output_first)；修正后 $($residentSection.sample_output_recovered)。")
} else {
    [void]$report.AppendLine("- **失败**：$($residentSection.error)")
}
[void]$report.AppendLine('')
[void]$report.AppendLine('## 1b) 含空格绝对路径 + 不同 cwd 编译')
[void]$report.AppendLine('')
if ($spaceSection.passed) {
    [void]$report.AppendLine("- 工作目录=$($spaceSection.cwd)，目标 class=$($spaceSection.target_class)。")
    [void]$report.AppendLine("- 预存旧 class 已替换且时间戳推进；相同字节重写后时间戳再次推进；错误 cwd 下 class 数量=$($spaceSection.wrong_cwd_class_count)。")
} else {
    [void]$report.AppendLine("- **失败**：$($spaceSection.error)")
}
[void]$report.AppendLine('')
[void]$report.AppendLine('## 2) 真实 Agent reload：WatchService 定向加速方法替换')
[void]$report.AppendLine('')
if ($agentSection.passed) {
    [void]$report.AppendLine("- 同一 PID=$($agentSection.pid)，session=$($agentSection.session)；$($agentSection.rounds) 轮 Main + 内部类 Main\$Inner 替换。")
    [void]$report.AppendLine("- 从 javac 结束到状态 reloaded 且 Java 输出更新耗时：$(@($agentSection.reload_latencies.rounds_ms) -join ', ') ms；avg=$($agentSection.reload_latencies.avg_ms)ms，min=$($agentSection.reload_latencies.min_ms)ms，max=$($agentSection.reload_latencies.max_ms)ms。")
    [void]$report.AppendLine("- 刷新请求独立回执：target/session=$($agentSection.session), seq=$($agentSection.refresh_request_seq)。")
    [void]$report.AppendLine("- 新目录 not_loaded 发现耗时：$($agentSection.new_directory_discovery_ms)ms（state=$($agentSection.new_directory_state)），期间未停服。")
} else {
    [void]$report.AppendLine("- **失败**：$($agentSection.error)")
}
[void]$report.AppendLine('')
[void]$report.AppendLine('## 3) Agent 重名冲突保护')
[void]$report.AppendLine('')
if ($conflictSection.passed) {
    [void]$report.AppendLine("- 同一 PID=$($conflictSection.pid)，多输出根同名类返回 state=$($conflictSection.state)，服务未停止。")
} else {
    [void]$report.AppendLine("- **失败**：$($conflictSection.error)")
}
[void]$report.AppendLine('')
[void]$report.AppendLine('## 边界与未验证范围')
[void]$report.AppendLine('')
[void]$report.AppendLine('- 本脚本是独立 JDK17/命令行验证，不等同于真实 OpenIDEA 宿主内点击、存储/设置持久化、WASM timer/Child 全链路端到端实测；插件内宿主交互由 Rust 单测与 MockHost 覆盖。')
[void]$report.AppendLine('- WatchService 的失败/溢出回退由 Java 代码路径与正常/新目录/冲突场景覆盖，未在脚本中注入文件系统 ACL/监听器故障。')
Write-Utf8 (Join-Path $outDir 'report.md') $report.ToString()
Write-Output "perf018 result: $(if ($script:failures.Count -eq 0) { 'passed' } else { 'failed' }) -> $outDir"
if ($script:failures.Count -gt 0) {
    $script:failures | ForEach-Object { Write-Output "FAIL: $_" }
    exit 1
}
exit 0
