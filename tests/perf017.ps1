param(
    [string]$Jar = '',
    [string]$OutputDir = '',
    [int]$Rounds = 3
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$repo = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($Jar)) { $Jar = Join-Path $repo 'release\echo-agent-0.17.0.jar' }
$jarPath = (Resolve-Path -LiteralPath $Jar).Path
$jarSlash = $jarPath -replace '\\', '/'
if ([string]::IsNullOrWhiteSpace($OutputDir)) {
    $OutputDir = Join-Path ([IO.Path]::GetTempPath()) ("echo-perf017-" + (Get-Date -Format 'yyyyMMdd-HHmmss'))
}
$outDir = [IO.Path]::GetFullPath($OutputDir)
if (Test-Path -LiteralPath $outDir) { Remove-Item -LiteralPath $outDir -Recurse -Force }
New-Item -ItemType Directory -Force -Path $outDir | Out-Null
$utf8 = New-Object Text.UTF8Encoding($false)
$java = if ($env:JAVA_HOME) { Join-Path $env:JAVA_HOME 'bin\java.exe' } else { 'java' }
$javac = if ($env:JAVA_HOME) { Join-Path $env:JAVA_HOME 'bin\javac.exe' } else { 'javac' }
if (!(Test-Path -LiteralPath $java)) { $java = 'java' }
if (!(Test-Path -LiteralPath $javac)) { $javac = 'javac' }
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
function Read-JsonFile([string]$path) {
    if (!(Test-Path -LiteralPath $path)) { return $null }
    try { return Get-Content -LiteralPath $path -Raw -ErrorAction Stop | ConvertFrom-Json } catch { return $null }
}
function Wait-Status([string]$path, [scriptblock]$predicate, [string]$what, [int]$timeoutMs = 20000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        $s = Read-JsonFile $path
        if ($s -ne $null -and (& $predicate $s)) { return $s }
        Start-Sleep -Milliseconds 50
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
        Start-Sleep -Milliseconds 50
    }
    $content = if (Test-Path -LiteralPath $path) { Get-Content -LiteralPath $path -Raw } else { '<missing>' }
    throw "Timed out waiting for $what. Content tail: $($content.Substring([math]::Max(0, $content.Length - 1000)))"
}
function Invoke-Timed([string[]]$CommandArgs) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $old = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $output = & $CommandArgs[0] @($CommandArgs[1..($CommandArgs.Length - 1)]) 2>&1
        $code = $LASTEXITCODE
    } finally { $ErrorActionPreference = $old }
    $sw.Stop()
    if ($code -ne 0) { throw "Command failed ($code): $($CommandArgs -join ' ')`n$($output -join "`n")" }
    return [ordered]@{ ms = [math]::Round($sw.Elapsed.TotalMilliseconds, 1); output = ($output -join "`n") }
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
function Write-AppSource([string]$path, [int]$value) {
    Write-Utf8 $path @"
public class Main {
    static int value() { return $value; }
    public static void main(String[] args) throws Exception {
        java.nio.file.Path stop = java.nio.file.Paths.get(args[0]);
        while (!java.nio.file.Files.exists(stop)) {
            System.out.println("VALUE=" + value());
            System.out.flush();
            Thread.sleep(120);
        }
    }
}
"@
}

# ---------------------------------------------------------------------------
# 1) 真实 reload 模式：Java 类重定义 + 启动忽略历史请求 + refresh 轮询/回执保留
# ---------------------------------------------------------------------------
$reloadSection = [ordered]@{ passed = $false }
try {
    $work = Join-Path $outDir 'reload'
    $src = Join-Path $work 'src'
    $classes = Join-Path $work 'classes'
    New-Item -ItemType Directory -Force -Path $src, $classes, (Join-Path $work '.echo-agent') | Out-Null
    Write-AppSource (Join-Path $src 'Main.java') 1
    & $javac -encoding UTF-8 -d $classes (Join-Path $src 'Main.java')
    if ($LASTEXITCODE -ne 0) { throw 'reload fixture v1 compile failed' }
    $config = Join-Path $work '.echo-agent/agent.properties'
    $classesSlash = ($classes -replace '\\', '/')
    Write-Utf8 $config "mode=reload`nroot.0=$classesSlash`n"
    $statusPath = Join-Path $work '.echo-agent/status.json'
    $requestPath = Join-Path $work '.echo-agent/refresh-request.json'
    # 启动前放置历史残留请求：Agent 必须忽略，不得在启动时重放或覆盖回执。
    Write-Utf8 $requestPath '{"target":"stale-session","seq":999,"kind":"auto-mapper"}'
    $stopPath = Join-Path $work 'stop.flag'
    $stdout = Join-Path $work 'app.out.log'
    $stderr = Join-Path $work 'app.err.log'
    $agentArg = "-javaagent:$jarSlash=$($config -replace '\\', '/')"
    $proc = Start-Process -FilePath $java -ArgumentList (@($agentArg, '-cp', $classes, 'Main', $stopPath) | ForEach-Object { Quote-Arg $_ }) `
        -WorkingDirectory $work -RedirectStandardOutput $stdout -RedirectStandardError $stderr -PassThru -WindowStyle Hidden
    try {
        $ready = Wait-Status $statusPath { param($s) $s.mode -eq 'reload' -and $s.state -eq 'ready' } 'reload agent ready'
        $session = [string]$ready.session
        if ([string]::IsNullOrWhiteSpace($session)) { throw 'ready status has no session' }
        if ([string]$ready.request_target -ne '' -or [int]$ready.request_seq -ne 0) { throw 'startup must ignore stale refresh request receipt' }
        $null = Wait-Text $stdout 'VALUE=1' 'initial Java output'

        # 真实 reload 模式方法体重定义：同 PID，输出变为 2。
        Write-AppSource (Join-Path $src 'Main.java') 2
        & $javac -encoding UTF-8 -d $classes (Join-Path $src 'Main.java')
        if ($LASTEXITCODE -ne 0) { throw 'reload fixture v2 compile failed' }
        $reloaded = Wait-Status $statusPath { param($s) $s.state -eq 'reloaded' -and [int]$s.reload_count -ge 1 } 'reload v2'
        if ([string]$reloaded.pid -ne [string]$ready.pid) { throw "reload changed PID: $($ready.pid) -> $($reloaded.pid)" }
        $null = Wait-Text $stdout 'VALUE=2' 'reloaded Java output v2'

        # reload 模式轮询刷新请求：匹配回执出现，且后续类扫描不覆盖回执字段。
        $seq = 1001
        Write-Utf8 $requestPath (ConvertTo-Json @{ target = $session; seq = $seq; kind = 'auto-mapper' } -Compress)
        $refreshed = Wait-Status $statusPath { param($s) [string]$s.request_target -eq $session -and [int]$s.request_seq -eq $seq } 'reload mode refresh receipt'
        if ([string]$refreshed.session -ne $session) { throw 'refresh receipt session mismatch' }

        # 刷新回执之后继续类重定义：同 PID、输出变为 3，且回执字段不被类扫描覆盖。
        Write-AppSource (Join-Path $src 'Main.java') 3
        & $javac -encoding UTF-8 -d $classes (Join-Path $src 'Main.java')
        if ($LASTEXITCODE -ne 0) { throw 'reload fixture v3 compile failed' }
        $after = Wait-Status $statusPath { param($s) $s.state -eq 'reloaded' -and [string]$s.class -match 'Main' -and [int]$s.reload_count -ge 2 } 'reload v3 after refresh'
        $null = Wait-Text $stdout 'VALUE=3' 'reloaded Java output v3'
        if ([string]$after.request_target -ne $session -or [int]$after.request_seq -ne 1001) {
            throw "reload batch overwrote refresh receipt: target=$($after.request_target) seq=$($after.request_seq)"
        }
        Write-Utf8 $stopPath 'stop'
        if (!$proc.WaitForExit(10000)) { try { $proc.Kill() } catch { } }
    } finally {
        if ($proc -and !$proc.HasExited) { try { $proc.Kill() } catch { } }
    }
    $appOut = ''
    if (Test-Path -LiteralPath $stdout) { $appOut = [string](Get-Content -LiteralPath $stdout -Raw) }
    $appErr = ''
    if (Test-Path -LiteralPath $stderr) { $appErr = [string](Get-Content -LiteralPath $stderr -Raw) }
    if ($appOut -notmatch 'Ignored stale refresh request present at startup') { throw 'stale request was not ignored at startup' }
    if ($appOut -match 'Rejected refresh request for another Agent UUID: target=stale-session') { throw 'stale request was replayed as new request' }
    if ($appErr -and $appErr.Trim() -ne '') { throw "reload app stderr not empty: $appErr" }
    $reloadSection = [ordered]@{
        passed = $true
        mode = 'reload'
        pid = [string]$ready.pid
        session = $session
        reload_count = [int]$after.reload_count
        v1_to_v2_reloaded = $true
        v3_after_refresh_reloaded = $true
        refresh_request_target = [string]$after.request_target
        refresh_request_seq = [int]$after.request_seq
        stale_startup_request_ignored = $true
        java_stdout_lines = @($appOut -split "`r?`n" | Where-Object { $_ -match '^VALUE=' } | Select-Object -Unique)
    }
} catch {
    $errMsg = "$($_.Exception.Message) (line $($_.InvocationInfo.ScriptLineNumber))"
    $script:failures.Add("reload: $errMsg")
    $reloadSection = [ordered]@{ passed = $false; error = $errMsg }
    try { if ($proc -and !$proc.HasExited) { $proc.Kill() } } catch { }
}

# ---------------------------------------------------------------------------
# 2) 相同 Java 样例：javac 旧参数 vs 低启动开销 JVM 参数多轮对比
# ---------------------------------------------------------------------------
$javacSection = [ordered]@{ passed = $false }
try {
    if ($Rounds -lt 2) { throw "Rounds must be >= 2, got $Rounds" }
    $jwork = Join-Path $outDir 'javac-bench'
    $psrc = Join-Path $jwork 'processor-src\demo'
    $pclasses = Join-Path $jwork 'processor-classes'
    $ssrc = Join-Path $jwork 'sample-src\demo'
    New-Item -ItemType Directory -Force -Path $psrc, $pclasses, $ssrc | Out-Null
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
    & $javac -encoding UTF-8 -d $pclasses (Join-Path $psrc 'Mark.java') (Join-Path $psrc 'MarkProcessor.java')
    if ($LASTEXITCODE -ne 0) { throw 'processor compile failed' }
    Write-Utf8 (Join-Path $jwork 'processor-classes\META-INF\services\javax.annotation.processing.Processor') "demo.MarkProcessor`n"
    $methods = (0..39 | ForEach-Object { "    static int m$_() { return $_ * 3 + 1; }" }) -join "`n"
    $expr = (0..39 | ForEach-Object { "m$_()" }) -join ' + '
    Write-Utf8 (Join-Path $ssrc 'Sample.java') @"
package demo;
@Mark
public class Sample {
$methods
    public static int sum() { return $expr; }
}
"@
    $procPath = ($pclasses -replace '\\', '/')
    $oldArgs = @('-nowarn', '-encoding', 'UTF-8', '-cp', $procPath, '-processorpath', $procPath, '-processor', 'demo.MarkProcessor')
    $newJvm = @('-XX:TieredStopAtLevel=1', '-XX:+UseSerialGC', '-Xshare:auto', '-XX:-UsePerfData')
    $oldTimes = New-Object System.Collections.Generic.List[double]
    $newTimes = New-Object System.Collections.Generic.List[double]
    for ($r = 1; $r -le $Rounds; $r++) {
        $oldOut = Join-Path $jwork "old-$r"
        $newOut = Join-Path $jwork "new-$r"
        New-Item -ItemType Directory -Force -Path $oldOut, $newOut | Out-Null
        $oldArgfile = Join-Path $jwork "old-$r.argfile"
        Write-Utf8 $oldArgfile (($oldArgs + @('-d', ($oldOut -replace '\\', '/'), ((Join-Path $ssrc 'Sample.java') -replace '\\', '/'))) -join "`n")
        $r1 = Invoke-Timed (@($java, '-m', 'jdk.compiler/com.sun.tools.javac.Main', "@$oldArgfile"))
        if (!(Test-Path -LiteralPath (Join-Path $oldOut 'demo\GeneratedByProcessor.class'))) { throw 'old javac did not run annotation processor' }
        $oldTimes.Add($r1.ms)

        $newArgfile = Join-Path $jwork "new-$r.argfile"
        Write-Utf8 $newArgfile (($oldArgs + @('-d', ($newOut -replace '\\', '/'), ((Join-Path $ssrc 'Sample.java') -replace '\\', '/'))) -join "`n")
        $r2 = Invoke-Timed (@($java) + $newJvm + @('-m', 'jdk.compiler/com.sun.tools.javac.Main', "@$newArgfile"))
        if (!(Test-Path -LiteralPath (Join-Path $newOut 'demo\GeneratedByProcessor.class'))) { throw 'optimized javac disabled annotation processing' }
        $newTimes.Add($r2.ms)
    }
    $oldStats = Get-Stats $oldTimes
    $newStats = Get-Stats $newTimes
    if ($oldArgs -contains '-proc:none' -or $newJvm -contains '-proc:none') { throw 'annotation processing must stay enabled' }
    $javacSection = [ordered]@{
        passed = $true
        rounds = $Rounds
        sample = 'same demo.Sample.java with working annotation processor demo.MarkProcessor'
        old_jvm_args = @()
        new_jvm_args = $newJvm
        annotation_processing_enabled = $true
        old = $oldStats
        new = $newStats
        avg_saved_ms = [math]::Round($oldStats.avg_ms - $newStats.avg_ms, 1)
    }
} catch {
    $script:failures.Add("javac: $($_.Exception.Message)")
    $javacSection = [ordered]@{ passed = $false; error = $_.Exception.Message }
}

# ---------------------------------------------------------------------------
# 3) 报告
# ---------------------------------------------------------------------------
$sha = (Get-FileHash -LiteralPath $jarPath -Algorithm SHA256).Hash.ToLowerInvariant()
$javaVersion = (& $java -version 2>&1 | Select-Object -First 1)
$result = [ordered]@{
    generated_at = (Get-Date).ToString('o')
    jar = $jarPath
    jar_sha256 = $sha
    java = [string]$javaVersion
    reload = $reloadSection
    javac = $javacSection
    failures = @($script:failures)
    passed = ($script:failures.Count -eq 0)
}
Write-Utf8 (Join-Path $outDir 'result.json') (ConvertTo-Json $result -Depth 8)
$report = New-Object System.Text.StringBuilder
[void]$report.AppendLine('# Echo Hot Reload 0.17.0 perf017 报告')
[void]$report.AppendLine('')
[void]$report.AppendLine("- JAR：$jarPath")
[void]$report.AppendLine("- JAR SHA256：$sha")
[void]$report.AppendLine("- Java：$javaVersion")
[void]$report.AppendLine("- 结果：$(if ($script:failures.Count -eq 0) { 'passed' } else { 'failed' })")
[void]$report.AppendLine('')
[void]$report.AppendLine('## 1) 真实 reload 模式验证')
[void]$report.AppendLine('')
if ($reloadSection.passed) {
    [void]$report.AppendLine('- 模式：mode=reload，Agent 轮询刷新请求并保留 Java 类重定义能力。')
    [void]$report.AppendLine("- 同一 PID：$($reloadSection.pid)；session：$($reloadSection.session)。")
    [void]$report.AppendLine("- v1→v2 真实 redefineClasses 输出变化，v2→v3 在刷新请求回执后仍可重定义；reload_count=$($reloadSection.reload_count)。")
    [void]$report.AppendLine("- 启动残留 refresh-request（seq=999）被忽略；匹配刷新请求 target/session+seq=$($reloadSection.refresh_request_seq) 回执保留。")
    [void]$report.AppendLine("- Java 输出去重值：$(@($reloadSection.java_stdout_lines) -join ', ')")
} else {
    [void]$report.AppendLine("- **失败**：$($reloadSection.error)")
}
[void]$report.AppendLine('')
[void]$report.AppendLine('## 2) 相同 Java 样例 javac 优化前后多轮对比')
[void]$report.AppendLine('')
if ($javacSection.passed) {
    [void]$report.AppendLine("- 轮数：$($javacSection.rounds)；样例：$($javacSection.sample)。")
    [void]$report.AppendLine('- 注解处理：旧/新参数均实际运行 demo.MarkProcessor 并生成 GeneratedByProcessor.class，未使用 -proc:none。')
    [void]$report.AppendLine("- 旧参数：java -m jdk.compiler/com.sun.tools.javac.Main @argfile；轮次耗时：$(@($javacSection.old.rounds_ms) -join ', ') ms；avg=$($javacSection.old.avg_ms)ms，min=$($javacSection.old.min_ms)ms。")
    [void]$report.AppendLine("- 新参数：$(@($javacSection.new_jvm_args) -join ' ')；轮次耗时：$(@($javacSection.new.rounds_ms) -join ', ') ms；avg=$($javacSection.new.avg_ms)ms，min=$($javacSection.new.min_ms)ms。")
    [void]$report.AppendLine("- 平均节省：$($javacSection.avg_saved_ms) ms（短进程 javac 启动占比高，仅代表本机该样例实测）。")
} else {
    [void]$report.AppendLine("- **失败**：$($javacSection.error)")
}
[void]$report.AppendLine('')
[void]$report.AppendLine('## 未验证范围')
[void]$report.AppendLine('')
[void]$report.AppendLine('- 本脚本是独立临时 JVM/命令行验证，不等于真实 OpenIDEA 宿主内点击与事件端到端测试。')
Write-Utf8 (Join-Path $outDir 'report.md') $report.ToString()
Write-Output "perf017 result: $(if ($script:failures.Count -eq 0) { 'passed' } else { 'failed' }) -> $outDir"
if ($script:failures.Count -gt 0) {
    $script:failures | ForEach-Object { Write-Output "FAIL: $_" }
    exit 1
}
exit 0
