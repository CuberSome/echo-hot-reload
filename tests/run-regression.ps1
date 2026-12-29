param(
    [string]$Jar = '',
    [int]$Updates = 100,
    [switch]$SkipTwoProject,
    [switch]$SkipSpring,
    [switch]$SkipToolbar
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($Jar)) { $Jar = Join-Path $repo 'dist\echo-agent.jar' }
$jarPath = (Resolve-Path -LiteralPath $Jar).Path
$jar = $jarPath -replace '\\', '/'
$workBase = Join-Path $repo 'target\regression-0.8.8'
if (Test-Path -LiteralPath $workBase) { Remove-Item -LiteralPath $workBase -Recurse -Force }
New-Item -ItemType Directory -Force -Path $workBase | Out-Null
$utf8 = New-Object Text.UTF8Encoding($false)

function Write-Utf8([string]$path, [string]$text) {
    $dir = Split-Path -Parent $path
    if ($dir -and !(Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    [IO.File]::WriteAllText($path, $text, $utf8)
}
function Read-JsonFile([string]$path) {
    if (!(Test-Path -LiteralPath $path)) { return $null }
    try { return Get-Content -LiteralPath $path -Raw | ConvertFrom-Json } catch { return $null }
}
function Wait-StatusFile([string]$path, [scriptblock]$predicate, [string]$what, [int]$timeoutMs = 15000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        $s = Read-JsonFile $path
        if ($s -ne $null -and (& $predicate $s)) { return $s }
        Start-Sleep -Milliseconds 50
    }
    $content = if (Test-Path -LiteralPath $path) { Get-Content -LiteralPath $path -Raw } else { '<missing>' }
    throw "Timed out waiting for $what. Status: $content"
}
function Output-HasValue([string]$path, [int]$value) {
    if (!(Test-Path -LiteralPath $path)) { return $false }
    try {
        $text = Get-Content -LiteralPath $path -Raw
        return $text -match ("(?m)^VALUE=" + $value + "\r?$")
    } catch { return $false }
}
function Wait-OutputValue([string]$path, [int]$value, [int]$timeoutMs = 12000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (Output-HasValue $path $value) { return $true }
        Start-Sleep -Milliseconds 15
    }
    return $false
}
function Wait-TextContains([string]$path, [string]$needle, [int]$timeoutMs = 10000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (Test-Path -LiteralPath $path) {
            try {
                $text = Get-Content -LiteralPath $path -Raw
                if ($text -match [regex]::Escape($needle)) { return $true }
            } catch { }
        }
        Start-Sleep -Milliseconds 50
    }
    return $false
}
function Stop-JavaProcess($proc, [string]$stopPath) {
    if ($stopPath) { try { New-Item -ItemType File -Force -Path $stopPath | Out-Null } catch { } }
    if ($proc -and !$proc.HasExited) {
        if (!$proc.WaitForExit(5000)) { try { $proc.Kill() } catch { } }
    }
}
function Get-Sha256([string]$path) {
    $sha = [Security.Cryptography.SHA256]::Create()
    try { return ([BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($path)))).Replace('-', '').ToLowerInvariant() }
    finally { $sha.Dispose() }
}

# ---------------------------------------------------------------------------
# 1) 同一 JVM：预编译 100+ 个不同方法体，逐次替换并等待实际输出；中途结构变更与恢复。
# ---------------------------------------------------------------------------
$mainWork = Join-Path $workBase 'main'
$mainClasses = Join-Path $mainWork 'classes'
$mainSrc = Join-Path $mainWork 'src'
$mainVersions = Join-Path $mainWork 'versions'
$helperDir = Join-Path $workBase 'helper'
New-Item -ItemType Directory -Force -Path $mainClasses, $mainSrc, $mainVersions, $helperDir | Out-Null
$demoTemplate = @'
public class Demo {
    public static void main(String[] args) throws Exception {
        long last = -1;
        while (true) {
            int v = value();
            if (v != last) { System.out.println("VALUE=" + v); System.out.flush(); last = v; }
            Thread.sleep(20);
        }
    }
    static int value() { return __VALUE__; }
}
'@
$structTemplate = @'
public class Demo {
    static int extraField;
    public static void main(String[] args) throws Exception {
        long last = -1;
        while (true) {
            int v = value();
            if (v != last) { System.out.println("VALUE=" + v); System.out.flush(); last = v; }
            Thread.sleep(20);
        }
    }
    static int value() { return 9999; }
}
'@
$manifest = New-Object System.Collections.Generic.List[string]
for ($v = 1; $v -le ($Updates + 1); $v++) {
    $srcFile = Join-Path $mainWork "src-v$v\Demo.java"
    Write-Utf8 $srcFile ($demoTemplate -replace '__VALUE__', [string]$v)
    $manifest.Add("$srcFile|$(Join-Path $mainVersions "v$v")")
}
$structSrc = Join-Path $mainWork 'src-struct\Demo.java'
Write-Utf8 $structSrc $structTemplate
$manifest.Add("$structSrc|$(Join-Path $mainVersions 'vstruct')")
$manifestPath = Join-Path $mainWork 'compile-manifest.txt'
Write-Utf8 $manifestPath (($manifest -join "`n") + "`n")
$precompileSrc = @'
import javax.tools.*;
import java.io.*;
import java.nio.charset.StandardCharsets;
import java.nio.file.*;
import java.util.*;
public class Precompile {
    public static void main(String[] args) throws Exception {
        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        if (compiler == null) throw new IllegalStateException("javac compiler unavailable");
        for (String line : Files.readAllLines(Paths.get(args[0]), StandardCharsets.UTF_8)) {
            if (line.trim().isEmpty()) continue;
            String[] parts = line.split("\\|", 2);
            Path src = Paths.get(parts[0]);
            Path out = Paths.get(parts[1]);
            Files.createDirectories(out);
            try (StandardJavaFileManager fm = compiler.getStandardFileManager(null, null, StandardCharsets.UTF_8)) {
                Iterable<? extends JavaFileObject> units = fm.getJavaFileObjects(src.toFile());
                List<String> options = Arrays.asList("--release", "8", "-encoding", "UTF-8", "-d", out.toString());
                boolean ok = compiler.getTask(null, fm, null, options, null, units).call();
                if (!ok) throw new IllegalStateException("compile failed: " + src);
            }
        }
        System.out.println("PRECOMPILED=" + args.length);
    }
}
'@
Write-Utf8 (Join-Path $helperDir 'Precompile.java') $precompileSrc
& javac --release 8 -encoding UTF-8 -d $helperDir (Join-Path $helperDir 'Precompile.java')
if ($LASTEXITCODE -ne 0) { throw 'Precompile helper compile failed' }
& java -cp $helperDir Precompile $manifestPath
if ($LASTEXITCODE -ne 0) { throw 'Precompile failed' }
Copy-Item -LiteralPath (Join-Path $mainVersions 'v1\Demo.class') -Destination (Join-Path $mainClasses 'Demo.class') -Force
$mainConfig = Join-Path $mainWork 'agent.properties'
Write-Utf8 $mainConfig ("root.0=" + ($mainClasses -replace '\\', '/') + "`n")
$mainStatus = Join-Path $mainWork 'status.json'
$mainOut = Join-Path $mainWork 'stdout.log'
$mainErr = Join-Path $mainWork 'stderr.log'
$mainProc = Start-Process -FilePath 'java' -ArgumentList @("-javaagent:$jar=$mainConfig", '-cp', $mainClasses, 'Demo') -WorkingDirectory $mainWork -RedirectStandardOutput $mainOut -RedirectStandardError $mainErr -PassThru -WindowStyle Hidden
$latencies = New-Object System.Collections.Generic.List[double]
$updateFailures = 0
$structuralOk = $false
$restoreOk = $false
try {
    $ready = Wait-StatusFile $mainStatus { param($s) $s.state -eq 'ready' } 'main agent ready'
    if ($ready.pid -ne [string]$mainProc.Id) { throw "status pid $($ready.pid) != process $($mainProc.Id)" }
    if (!(Wait-OutputValue $mainOut 1 5000)) { throw 'initial VALUE=1 not observed' }
    $session = $ready.session
    $firstLast = [int]($Updates / 2)
    $restoreStart = $firstLast + 1
    $lastValue = $Updates + 1
    $expectedReloads = 0
    $lastValueBeforeStruct = 1
    function Install-Compat([int]$value, [int]$sequence) {
        $dest = Join-Path $mainClasses 'Demo.class'
        Copy-Item -LiteralPath (Join-Path $mainVersions "v$value\Demo.class") -Destination $dest -Force
        (Get-Item -LiteralPath $dest).LastWriteTimeUtc = [DateTime]::UtcNow.AddMilliseconds($sequence)
    }
    for ($value = 2; $value -le $firstLast; $value++) {
        $expectedReloads++
        $sw = [Diagnostics.Stopwatch]::StartNew()
        Install-Compat $value $value
        $observed = Wait-OutputValue $mainOut $value 12000
        $sw.Stop()
        if (!$observed) {
            $updateFailures++
            Write-Output "UPDATE_FAIL value=$value latency_timeout_ms=$($sw.ElapsedMilliseconds)"
            continue
        }
        $latencies.Add($sw.Elapsed.TotalMilliseconds)
        $st = Wait-StatusFile $mainStatus { param($s) $s.reload_count -eq $expectedReloads -and $s.state -eq 'reloaded' -and $s.pending_failures -eq 0 -and $s.pending_restart -eq $false } "reload_count=$expectedReloads value=$value"
        if ($st.pid -ne [string]$mainProc.Id -or $st.session -ne $session) { throw 'JVM/Agent identity changed during method updates' }
        $lastValueBeforeStruct = $value
    }
    # 中途结构变更（新增字段）：必须拒绝并提示需要重启服务，JVM 保留旧方法体。
    $structDest = Join-Path $mainClasses 'Demo.class'
    Copy-Item -LiteralPath (Join-Path $mainVersions 'vstruct\Demo.class') -Destination $structDest -Force
    (Get-Item -LiteralPath $structDest).LastWriteTimeUtc = [DateTime]::UtcNow.AddMilliseconds(5000)
    $structStatus = Wait-StatusFile $mainStatus { param($s) $s.state -eq 'restart_required' -and $s.pending_restart -eq $true } 'structural restart_required'
    $structMessage = [string]$structStatus.message
    $structFailure = $structStatus.failures.Demo
    if ($structMessage -notmatch 'Restart required' -and ([string]$structFailure) -notmatch 'Restart required') { throw "structural failure must require restart: $($structStatus | ConvertTo-Json -Compress)" }
    if ($structStatus.pending_failures -ne 1) { throw "expected one pending failure: $($structStatus.pending_failures)" }
    Start-Sleep -Milliseconds 700
    if (Output-HasValue $mainOut 9999) { throw 'structural class was incorrectly applied' }
    $structuralOk = $true
    Write-Output "STRUCTURAL_FAILURE_OK state=$($structStatus.state) pending_restart=true message_requires_restart=true old_value_kept=$lastValueBeforeStruct"
    # 恢复兼容方法体后必须能继续热更新，并清除待重启/失败状态。
    for ($value = $restoreStart; $value -le $lastValue; $value++) {
        $expectedReloads++
        $sw = [Diagnostics.Stopwatch]::StartNew()
        Install-Compat $value $value
        $observed = Wait-OutputValue $mainOut $value 12000
        $sw.Stop()
        if (!$observed) {
            $updateFailures++
            Write-Output "UPDATE_FAIL value=$value latency_timeout_ms=$($sw.ElapsedMilliseconds)"
            continue
        }
        $latencies.Add($sw.Elapsed.TotalMilliseconds)
        $st = Wait-StatusFile $mainStatus { param($s) $s.reload_count -eq $expectedReloads -and $s.state -eq 'reloaded' -and $s.pending_failures -eq 0 -and $s.pending_restart -eq $false } "recovery reload_count=$expectedReloads value=$value"
        if ($st.pid -ne [string]$mainProc.Id -or $st.session -ne $session) { throw 'JVM/Agent identity changed after structural recovery' }
        if (!$restoreOk) {
            $restoreOk = $true
            Write-Output "RECOVERY_OK value=$value state=$($st.state) pending_failures=0 pending_restart=false reload_count=$($st.reload_count)"
        }
    }
    if ($mainProc.HasExited) { throw 'main JVM exited unexpectedly' }
    if ($latencies.Count -gt 0) {
        $sorted = @($latencies | Sort-Object)
        $avg = ($latencies | Measure-Object -Average).Average
        $p95 = $sorted[[int][math]::Floor(($sorted.Count - 1) * 0.95)]
        Write-Output ("METHOD_UPDATES_OK updates={0} failures={1} min_ms={2:N1} avg_ms={3:N1} p95_ms={4:N1} max_ms={5:N1}" -f $latencies.Count, $updateFailures, $sorted[0], $avg, $p95, $sorted[$sorted.Count - 1])
    } else {
        Write-Output "METHOD_UPDATES_OK updates=0 failures=$updateFailures"
    }
    if ($updateFailures -ne 0) { throw "method updates had $updateFailures failure(s)" }
    if ($latencies.Count -ne $Updates) { throw "expected $Updates method updates, observed $($latencies.Count)" }
    if (!$structuralOk -or !$restoreOk) { throw 'structural change recovery not completed' }
} finally {
    Stop-JavaProcess $mainProc $null
}

# ---------------------------------------------------------------------------
# 2) 同批好坏类：Good 方法体 + Bad 结构变更 -> 部分成功；继续改 Good 不冒充全部成功；修复 Bad 后恢复全部成功。
# ---------------------------------------------------------------------------
$batchWork = Join-Path $workBase 'batch'
$batchClasses = Join-Path $batchWork 'classes'
$batchSrc = Join-Path $batchWork 'src'
New-Item -ItemType Directory -Force -Path $batchClasses, $batchSrc | Out-Null
function Compile-JavaSource([string]$name, [string]$source, [string]$tag) {
    $srcFile = Join-Path $batchSrc "$name.java"
    Write-Utf8 $srcFile $source
    $outDir = Join-Path $batchWork "out-$tag-$name"
    New-Item -ItemType Directory -Force -Path $outDir | Out-Null
    & javac --release 8 -encoding UTF-8 -cp $batchClasses -d $outDir $srcFile
    if ($LASTEXITCODE -ne 0) { throw "batch javac failed $name $tag" }
    return $outDir
}
function Install-ClassFrom([string]$name, [string]$outDir) {
    $dest = Join-Path $batchClasses "$name.class"
    Copy-Item -LiteralPath (Join-Path $outDir "$name.class") -Destination $dest -Force
    (Get-Item -LiteralPath $dest).LastWriteTimeUtc = [DateTime]::UtcNow.AddMilliseconds($script:batchSeq)
    $script:batchSeq += 1
}
function Install-JavaSource([string]$name, [string]$source, [string]$tag) {
    Install-ClassFrom $name (Compile-JavaSource $name $source $tag)
}
$script:batchSeq = 1
$appSrc = @'
public class App {
    public static void main(String[] args) throws Exception {
        long last = -1;
        while (true) {
            int value = Good.value() * 10 + Bad.value();
            if (value != last) { System.out.println("VALUE=" + value); System.out.flush(); last = value; }
            Thread.sleep(20);
        }
    }
}
'@
function GoodSource([int]$v) { return "public class Good { static int value() { return $v; } }" }
function BadSource([int]$v) { return "public class Bad { static int value() { return $v; } }" }
function BadStructSource([int]$v) { return "public class Bad { static int extra; static int value() { return $v; } }" }
Install-JavaSource 'Good' (GoodSource 1) 'init'
Install-JavaSource 'Bad' (BadSource 1) 'init'
Install-JavaSource 'App' $appSrc 'init'
$batchConfig = Join-Path $batchWork 'agent.properties'
Write-Utf8 $batchConfig ("root.0=" + ($batchClasses -replace '\\', '/') + "`n")
$batchStatus = Join-Path $batchWork 'status.json'
$batchOut = Join-Path $batchWork 'stdout.log'
$batchErr = Join-Path $batchWork 'stderr.log'
$batchProc = Start-Process -FilePath 'java' -ArgumentList @("-javaagent:$jar=$batchConfig", '-cp', $batchClasses, 'App') -WorkingDirectory $batchWork -RedirectStandardOutput $batchOut -RedirectStandardError $batchErr -PassThru -WindowStyle Hidden
try {
    $ready = Wait-StatusFile $batchStatus { param($s) $s.state -eq 'ready' } 'batch agent ready'
    if (!(Wait-OutputValue $batchOut 11 5000)) { throw 'batch initial VALUE=11 not observed' }
    # 同一批：先分别编译，再在扫描间隔内先后替换两个 class，确保进入同一次扫描批次。
    $goodBatchDir = Compile-JavaSource 'Good' (GoodSource 2) 'batch'
    $badBatchDir = Compile-JavaSource 'Bad' (BadStructSource 1) 'batch'
    Install-ClassFrom 'Good' $goodBatchDir
    Install-ClassFrom 'Bad' $badBatchDir
    $batch = Wait-StatusFile $batchStatus { param($s) $s.state -eq 'partial_reload' -and $s.pending_restart -eq $true -and $s.pending_failures -eq 1 } 'partial_reload same batch'
    if (!(Wait-OutputValue $batchOut 21 5000)) { throw 'Good method body was not applied in mixed batch' }
    if ([string]$batch.failures.Bad -notmatch 'Restart required') { throw "Bad failure must state restart required: $($batch | ConvertTo-Json -Compress)" }
    Write-Output "SAME_BATCH_PARTIAL_OK state=$($batch.state) class=$($batch.class) pending_failures=$($batch.pending_failures) pending_restart=$($batch.pending_restart) VALUE=11->21"
    # 过期状态：Bad 仍未修复时再成功更新 Good，状态必须继续是部分成功，不能变成 reloaded/全部成功。
    Install-JavaSource 'Good' (GoodSource 3) 'partial'
    $partial = Wait-StatusFile $batchStatus { param($s) $s.state -eq 'partial_reload' -and $s.reload_count -eq 2 -and $s.pending_restart -eq $true } 'stale partial state after good update'
    if (!(Wait-OutputValue $batchOut 31 5000)) { throw 'second Good update not applied' }
    if ($partial.state -eq 'reloaded' -or $partial.pending_failures -ne 1) { throw "stale success state detected: $($partial | ConvertTo-Json -Compress)" }
    Write-Output "PARTIAL_STATE_NOT_STALE_OK state=$($partial.state) reload_count=$($partial.reload_count) pending_failures=$($partial.pending_failures) VALUE=21->31"
    # 修复 Bad 为兼容方法体：全部成功，待重启与失败清空。
    Install-JavaSource 'Bad' (BadSource 2) 'recover'
    $full = Wait-StatusFile $batchStatus { param($s) $s.state -eq 'reloaded' -and $s.reload_count -eq 3 -and $s.pending_failures -eq 0 -and $s.pending_restart -eq $false } 'full recovery after fixing bad class'
    if (!(Wait-OutputValue $batchOut 32 5000)) { throw 'Bad recovery was not applied' }
    Write-Output "BATCH_FULL_RECOVERY_OK state=$($full.state) reload_count=$($full.reload_count) pending_failures=$($full.pending_failures) pending_restart=$($full.pending_restart) VALUE=31->32"
} finally {
    Stop-JavaProcess $batchProc $null
}

# ---------------------------------------------------------------------------
# 3) 双项目隔离：同名目录两个 JVM，独立重载、锁冲突、A 退出不影响 B。
# ---------------------------------------------------------------------------
if (!$SkipTwoProject) {
    $twoWork = Join-Path $workBase 'two'
    $projA = Join-Path $twoWork 'alpha\demo'
    $projB = Join-Path $twoWork 'beta\demo'
    $twoDemo = @'
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;

public class Demo {
    public static int value() { return 1; }
    public static void main(String[] args) throws Exception {
        System.out.println("PID=" + java.lang.management.ManagementFactory.getRuntimeMXBean().getName().split("@")[0]);
        Path stop = Paths.get(args[0]);
        long end = System.currentTimeMillis() + 120000;
        while (System.currentTimeMillis() < end && !Files.exists(stop)) {
            System.out.println("VALUE=" + value());
            System.out.flush();
            Thread.sleep(100);
        }
    }
}
'@
    $quickSrc = @'
public class Quick {
    public static void main(String[] args) { System.out.println("SECOND_JVM_OK"); }
}
'@
    function New-TwoProject([string]$dir, [string]$demoSrc) {
        $classes = Join-Path $dir 'classes'
        $src = Join-Path $dir 'src'
        $agentDir = Join-Path $dir '.echo-agent'
        New-Item -ItemType Directory -Force -Path $classes, $src, $agentDir | Out-Null
        Write-Utf8 (Join-Path $src 'Demo.java') $demoSrc
        $config = Join-Path $agentDir 'agent.properties'
        Write-Utf8 $config ("root.0=" + ($classes -replace '\\', '/') + "`n")
        return [pscustomobject]@{ Dir = $dir; Classes = $classes; Src = $src; Config = $config; Status = (Join-Path $agentDir 'status.json') }
    }
    function Compile-TwoDemo($p, [int]$value, [string]$template) {
        Write-Utf8 (Join-Path $p.Src 'Demo.java') ($template -replace 'return 1;', "return $value;")
        & javac --release 8 -encoding UTF-8 -d $p.Classes (Join-Path $p.Src 'Demo.java')
        if ($LASTEXITCODE -ne 0) { throw "two-project compile failed value=$value" }
    }
    $pa = New-TwoProject $projA $twoDemo
    $pb = New-TwoProject $projB $twoDemo
    Compile-TwoDemo $pa 1 $twoDemo
    Compile-TwoDemo $pb 1 $twoDemo
    Write-Utf8 (Join-Path $pa.Src 'Quick.java') $quickSrc
    & javac --release 8 -encoding UTF-8 -d $pa.Classes (Join-Path $pa.Src 'Quick.java')
    if ($LASTEXITCODE -ne 0) { throw 'two-project Quick compile failed' }
    $outA = Join-Path $pa.Dir 'stdout.log'; $errA = Join-Path $pa.Dir 'stderr.log'; $stopA = Join-Path $pa.Dir 'stop.flag'
    $outB = Join-Path $pb.Dir 'stdout.log'; $errB = Join-Path $pb.Dir 'stderr.log'; $stopB = Join-Path $pb.Dir 'stop.flag'
    $procA = $null; $procB = $null; $procConflict = $null
    try {
        $procA = Start-Process -FilePath 'java' -ArgumentList @("-javaagent:$jar=$($pa.Config)", '-cp', $pa.Classes, 'Demo', $stopA) -WorkingDirectory $pa.Dir -RedirectStandardOutput $outA -RedirectStandardError $errA -PassThru -WindowStyle Hidden
        $procB = Start-Process -FilePath 'java' -ArgumentList @("-javaagent:$jar=$($pb.Config)", '-cp', $pb.Classes, 'Demo', $stopB) -WorkingDirectory $pb.Dir -RedirectStandardOutput $outB -RedirectStandardError $errB -PassThru -WindowStyle Hidden
        $readyA = Wait-StatusFile $pa.Status { param($s) $s.state -eq 'ready' } 'two-project A ready'
        $readyB = Wait-StatusFile $pb.Status { param($s) $s.state -eq 'ready' } 'two-project B ready'
        if ($readyA.pid -ne [string]$procA.Id -or $readyB.pid -ne [string]$procB.Id) { throw 'two-project status pid mismatch' }
        if ($readyA.session -eq $readyB.session) { throw 'two-project sessions must differ' }
        if (!(Wait-OutputValue $outA 1 5000) -or !(Wait-OutputValue $outB 1 5000)) { throw 'two-project initial values missing' }
        Write-Output "TWO_PROJECT_READY_OK pidA=$($procA.Id) pidB=$($procB.Id) sessionA=$($readyA.session) sessionB=$($readyB.session)"
        $statusABefore = Get-Content -LiteralPath $pa.Status -Raw
        $outC = Join-Path $pa.Dir 'conflict-stdout.log'; $errC = Join-Path $pa.Dir 'conflict-stderr.log'
        $procConflict = Start-Process -FilePath 'java' -ArgumentList @("-javaagent:$jar=$($pa.Config)", '-cp', $pa.Classes, 'Quick') -WorkingDirectory $pa.Dir -RedirectStandardOutput $outC -RedirectStandardError $errC -PassThru -WindowStyle Hidden
        if (!$procConflict.WaitForExit(10000)) { $procConflict.Kill(); throw 'two-project conflict JVM did not finish' }
        $conflictOut = Get-Content -LiteralPath $outC -Raw
        $conflictErr = Get-Content -LiteralPath $errC -Raw
        if ($conflictOut -notmatch 'SECOND_JVM_OK' -or $conflictErr -notmatch 'START_FAILED' -or $conflictErr -notmatch 'LOCK_CONFLICT') { throw "two-project lock conflict not reported: out=$conflictOut err=$conflictErr" }
        if ((Get-Content -LiteralPath $pa.Status -Raw) -ne $statusABefore) { throw 'conflict JVM overwrote project A status' }
        Write-Output 'TWO_PROJECT_LOCK_CONFLICT_OK status_unchanged=true'
        Compile-TwoDemo $pa 2 $twoDemo
        $null = Wait-StatusFile $pa.Status { param($s) $s.state -eq 'reloaded' -and $s.reload_count -eq 1 } 'two-project A reload'
        if (!(Wait-OutputValue $outA 2 5000)) { throw 'two-project A value did not update' }
        Start-Sleep -Milliseconds 700
        $statusB = Read-JsonFile $pb.Status
        if (Output-HasValue $outB 2) { throw 'project B observed project A reload' }
        if ($statusB.reload_count -ne 0) { throw "project B reload_count changed: $($statusB.reload_count)" }
        Write-Output 'TWO_PROJECT_A_ONLY_OK A_VALUE=1->2 B_VALUE=1 B_reload_count=0'
        Compile-TwoDemo $pb 7 $twoDemo
        $null = Wait-StatusFile $pb.Status { param($s) $s.state -eq 'reloaded' -and $s.reload_count -eq 1 } 'two-project B reload'
        if (!(Wait-OutputValue $outB 7 5000)) { throw 'two-project B value did not update' }
        Start-Sleep -Milliseconds 700
        $statusA = Read-JsonFile $pa.Status
        if (Output-HasValue $outA 7) { throw 'project A observed project B reload' }
        if ($statusA.reload_count -ne 1) { throw "project A reload_count changed: $($statusA.reload_count)" }
        Write-Output 'TWO_PROJECT_B_ONLY_OK B_VALUE=1->7 A_VALUE=2 A_reload_count=1'
        New-Item -ItemType File -Force -Path $stopA | Out-Null
        if (!$procA.WaitForExit(6000)) { $procA.Kill(); throw 'two-project A did not exit after stop flag' }
        if ($procB.HasExited) { throw 'two-project B exited when A stopped' }
        Compile-TwoDemo $pb 9 $twoDemo
        $reloadB2 = Wait-StatusFile $pb.Status { param($s) $s.state -eq 'reloaded' -and $s.reload_count -eq 2 } 'two-project B reload after A exit'
        if (!(Wait-OutputValue $outB 9 5000)) { throw 'two-project B value did not update after A exit' }
        if ($reloadB2.pid -ne [string]$procB.Id -or $reloadB2.session -ne $readyB.session) { throw 'two-project B identity changed' }
        Write-Output "TWO_PROJECT_STOP_A_B_OK pidB=$($procB.Id) sessionB=$($reloadB2.session) reload_count=$($reloadB2.reload_count) VALUE=7->9 same_process=true"
    } finally {
        Stop-JavaProcess $procA $stopA
        Stop-JavaProcess $procB $stopB
    }
}

# ---------------------------------------------------------------------------
# 4) Spring 刷新：真实 ContextRefresher 成功回执 + 失败回执反馈（离线本地 m2 依赖）。
# ---------------------------------------------------------------------------
if (!$SkipSpring) {
    $m2 = Join-Path $env:USERPROFILE '.m2\repository'
    $knownJars = @(
        'org\springframework\spring-context\5.3.39\spring-context-5.3.39.jar',
        'org\springframework\spring-beans\5.3.39\spring-beans-5.3.39.jar',
        'org\springframework\spring-core\5.3.39\spring-core-5.3.39.jar',
        'org\springframework\spring-aop\5.3.39\spring-aop-5.3.39.jar',
        'org\springframework\spring-expression\5.3.39\spring-expression-5.3.39.jar',
        'org\springframework\spring-jcl\5.3.39\spring-jcl-5.3.39.jar',
        'org\springframework\cloud\spring-cloud-context\3.1.8\spring-cloud-context-3.1.8.jar',
        'org\springframework\cloud\spring-cloud-commons\3.1.8\spring-cloud-commons-3.1.8.jar'
    )
    $cpParts = New-Object System.Collections.Generic.List[string]
    $missing = @()
    foreach ($rel in $knownJars) {
        $full = Join-Path $m2 $rel
        if (Test-Path -LiteralPath $full) { $cpParts.Add($full) } else { $missing += $rel }
    }
    if ($missing.Count -gt 0) {
        Write-Output "SPRING_SKIPPED missing_offline_jars=$($missing -join ',')"
    } else {
        $springWork = Join-Path $workBase 'spring'
        $springSrc = Join-Path $springWork 'src'
        $springClasses = Join-Path $springWork 'classes'
        New-Item -ItemType Directory -Force -Path $springSrc, $springClasses | Out-Null
        $cp = $cpParts -join ';'
        $fixtures = Join-Path $repo 'tests\fixtures\spring'
        Get-ChildItem -LiteralPath $fixtures -Filter '*.java' | ForEach-Object { Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $springSrc $_.Name) -Force }
        $javaFiles = Get-ChildItem -LiteralPath $springSrc -Filter '*.java' | ForEach-Object { $_.FullName }
        & javac --release 8 -encoding UTF-8 -cp $cp -d $springClasses @javaFiles
        if ($LASTEXITCODE -ne 0) { throw 'spring fixtures compile failed' }
        # 成功刷新 + 残留/错误目标/旧 seq 保护。
        $run1 = Join-Path $springWork 'success'
        New-Item -ItemType Directory -Force -Path $run1 | Out-Null
        $config1 = Join-Path $run1 'agent.properties'
        Write-Utf8 $config1 "mode=refresh-only`n"
        $status1 = Join-Path $run1 'status.json'
        $request1 = Join-Path $run1 'refresh-request.json'
        $out1 = Join-Path $run1 'stdout.log'
        $err1 = Join-Path $run1 'stderr.log'
        $stop1 = Join-Path $run1 'stop.flag'
        Write-Utf8 $request1 '{"seq":1,"target":"old-agent","session":"old-dbg","classes":["old.Class"],"error":null}'
        $proc1 = Start-Process -FilePath 'java' -ArgumentList @("-javaagent:$jar=$config1", '-cp', "$springClasses;$cp", 'SpringRefreshDemo', $stop1) -WorkingDirectory $run1 -RedirectStandardOutput $out1 -RedirectStandardError $err1 -PassThru -WindowStyle Hidden
        try {
            $ready1 = Wait-StatusFile $status1 { param($s) $s.state -eq 'ready' } 'spring success agent ready'
            if (!(Wait-TextContains $out1 'SPRING_READY' 10000)) { throw 'SpringRefreshDemo did not become ready' }
            Start-Sleep -Milliseconds 500
            $stale = Read-JsonFile $status1
            if ($stale.request_seq -ne 0 -or $stale.host_session -ne '') { throw "stale request must be ignored without session binding: $($stale | ConvertTo-Json -Compress)" }
            Write-Output "SPRING_STALE_OK session=$($ready1.session) host_session=''"
            Write-Utf8 $request1 '{"seq":2,"target":"wrong-agent","session":"dbg-1","classes":["demo.Foo"],"error":null}'
            $wrong = Wait-StatusFile $status1 { param($s) $s.request_seq -eq 2 } 'spring wrong target receipt'
            if ($wrong.state -ne 'refresh_failed' -or $wrong.host_session -ne '') { throw "wrong target must fail without binding: $($wrong | ConvertTo-Json -Compress)" }
            Write-Output "SPRING_WRONG_TARGET_OK state=$($wrong.state) host_session=''"
            $validJson = '{"seq":10,"target":"' + $ready1.session + '","session":"dbg-1","classes":["demo.Foo"],"error":null}'
            Write-Utf8 $request1 $validJson
            $ok = Wait-StatusFile $status1 { param($s) $s.request_seq -eq 10 -and $s.state -ne 'ready' } 'spring valid receipt'
            if ($ok.state -ne 'refreshed' -or $ok.host_session -ne '') { throw "valid refresh receipt unexpected: $($ok | ConvertTo-Json -Compress)" }
            Write-Output "SPRING_REFRESH_OK state=$($ok.state) host_session='' message=$($ok.message)"
            $beforeOld = Get-Content -LiteralPath $status1 -Raw
            $oldJson = '{"seq":9,"target":"' + $ready1.session + '","session":"dbg-old","classes":["old.Class"],"error":null}'
            Write-Utf8 $request1 $oldJson
            Start-Sleep -Milliseconds 600
            if ((Get-Content -LiteralPath $status1 -Raw) -ne $beforeOld) { throw 'older spring seq overwrote newer receipt' }
            Write-Output 'SPRING_OLD_SEQ_OK receipt_unchanged=true'
            $log1 = Get-Content -LiteralPath $out1 -Raw
            if ($log1 -notmatch 'REFRESH_CALL=1' -or $log1 -notmatch 'REFRESH_BEGIN' -or $log1 -notmatch 'REFRESH_END') { throw "SpringRefresher did not invoke ContextRefresher.refresh(): $log1" }
        } finally {
            Stop-JavaProcess $proc1 $stop1
        }
        # 失败刷新反馈：真实 Bean 抛异常 -> refresh_failed，回执 UUID/seq 匹配且原因可见。
        $run2 = Join-Path $springWork 'failure'
        New-Item -ItemType Directory -Force -Path $run2 | Out-Null
        $config2 = Join-Path $run2 'agent.properties'
        Write-Utf8 $config2 "mode=refresh-only`n"
        $status2 = Join-Path $run2 'status.json'
        $request2 = Join-Path $run2 'refresh-request.json'
        $out2 = Join-Path $run2 'stdout.log'
        $err2 = Join-Path $run2 'stderr.log'
        $stop2 = Join-Path $run2 'stop.flag'
        $proc2 = Start-Process -FilePath 'java' -ArgumentList @("-javaagent:$jar=$config2", '-cp', "$springClasses;$cp", 'FailingDemo', $stop2) -WorkingDirectory $run2 -RedirectStandardOutput $out2 -RedirectStandardError $err2 -PassThru -WindowStyle Hidden
        try {
            $ready2 = Wait-StatusFile $status2 { param($s) $s.state -eq 'ready' } 'spring failure agent ready'
            if (!(Wait-TextContains $out2 'READY' 10000)) { throw 'FailingDemo did not become ready' }
            $failJson = '{"seq":5,"target":"' + $ready2.session + '","classes":["a.B"],"error":null}'
            Write-Utf8 $request2 $failJson
            $failed = Wait-StatusFile $status2 { param($s) $s.request_seq -eq 5 } 'spring failure receipt'
            if ($failed.state -ne 'refresh_failed') { throw "refresh failure must report refresh_failed: $($failed | ConvertTo-Json -Compress)" }
            if ($failed.host_session -ne '' -or $failed.request_target -ne $ready2.session) { throw "refresh failure receipt metadata invalid: $($failed | ConvertTo-Json -Compress)" }
            if ([string]$failed.message -notmatch 'boom-refresh' -or [string]$failed.message -notmatch '1 failed') { throw "refresh failure reason missing: $($failed.message)" }
            Write-Output "SPRING_FAILURE_FEEDBACK_OK state=$($failed.state) request_seq=$($failed.request_seq) message=$($failed.message)"
        } finally {
            Stop-JavaProcess $proc2 $stop2
        }
    }
}

# ---------------------------------------------------------------------------
# 5) 工具栏 618 组条件组合（复用宿主 context.ts 原求值器，若本机证据文件存在）。
# ---------------------------------------------------------------------------
if (!$SkipToolbar) {
    $nodeExe = $null
    $pythonExe = $null
    $nodeCmd = Get-Command node -ErrorAction SilentlyContinue
    if ($nodeCmd) { $nodeExe = $nodeCmd.Source }
    if (!$nodeExe -and (Test-Path -LiteralPath 'D:\dev\node\node.exe')) { $nodeExe = 'D:\dev\node\node.exe' }
    $pythonCmd = Get-Command python -ErrorAction SilentlyContinue
    if ($pythonCmd) { $pythonExe = $pythonCmd.Source }
    if (!$pythonExe -and (Test-Path -LiteralPath 'C:\Users\admin\AppData\Local\Python\bin\python.exe')) { $pythonExe = 'C:\Users\admin\AppData\Local\Python\bin\python.exe' }
    $hostContext = Join-Path $repo 'target\openidea-evidence\src__platform__context.ts'
    $extract = Join-Path $repo 'target\ui-check\extract-toolbar-manifest.py'
    $verify = Join-Path $repo 'target\ui-check\verify-toolbar-when.mjs'
    if (!$nodeExe -or !$pythonExe -or !(Test-Path -LiteralPath $hostContext) -or !(Test-Path -LiteralPath $extract) -or !(Test-Path -LiteralPath $verify)) {
        Write-Output 'TOOLBAR_SKIPPED host_context_or_runtime_missing=true'
    } else {
        $toolbarManifest = Join-Path $workBase 'manifest-mainmenu-0.8.8.json'
        $toolbarResult = Join-Path $workBase 'toolbar-when-result-0.8.8.json'
        & $pythonExe $extract (Join-Path $repo 'plugin.toml') $toolbarManifest
        if ($LASTEXITCODE -ne 0) { throw 'toolbar manifest extraction failed' }
        Push-Location $repo
        try {
            & $nodeExe $verify $toolbarManifest $toolbarResult
            if ($LASTEXITCODE -ne 0) { throw 'toolbar 618 verification failed' }
        } finally { Pop-Location }
        $result = Read-JsonFile $toolbarResult
        if ($null -eq $result) { throw 'toolbar result json missing' }
        Write-Output ("TOOLBAR_618_OK cases={0} failed={1}" -f $result.cases, $result.failed)
    }
}
Write-Output "REGRESSION_COMPLETE jar_sha256=$(Get-Sha256 $jarPath)"
