param(
    [string]$Java = '',
    [string]$Javac = '',
    [string]$Jar = '',
    [string]$M2 = ''
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

$repo = Split-Path -Parent $PSScriptRoot

if ([string]::IsNullOrWhiteSpace($Java)) {
    $candidates = New-Object System.Collections.Generic.List[string]
    if ($env:JBR_HOME) { $candidates.Add((Join-Path $env:JBR_HOME 'bin\java.exe')) }
    $candidates.Add('D:\dev\jbr-17.0.14\jbr-17.0.14-windows-x64-b1367.22\bin\java.exe')
    if ($env:JAVA_HOME) { $candidates.Add((Join-Path $env:JAVA_HOME 'bin\java.exe')) }
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate) { $Java = $candidate; break }
    }
}
if ([string]::IsNullOrWhiteSpace($Java) -or !(Test-Path -LiteralPath $Java)) {
    throw "JBR java.exe not found; pass -Java <path>. Tried: $Java"
}
$java = (Resolve-Path -LiteralPath $Java).Path

if ([string]::IsNullOrWhiteSpace($Javac)) {
    $Javac = Join-Path (Split-Path -Parent $java) 'javac.exe'
}
if (!(Test-Path -LiteralPath $Javac)) {
    throw "javac.exe not found; pass -Javac <path>. Tried: $Javac"
}
$javac = (Resolve-Path -LiteralPath $Javac).Path

if ([string]::IsNullOrWhiteSpace($Jar)) {
    $releaseDir = Join-Path $repo 'release'
    $latest = $null
    if (Test-Path -LiteralPath $releaseDir) {
        $latest = Get-ChildItem -LiteralPath $releaseDir -Filter 'echo-agent-*.jar' -File |
            Where-Object { $_.Name -match '^echo-agent-\d+(?:\.\d+)*\.jar$' } |
            Sort-Object { [version]($_.BaseName.Substring('echo-agent-'.Length)) } |
            Select-Object -Last 1
    }
    if ($null -eq $latest) { throw 'Echo Agent jar not found in release; pass -Jar <path>' }
    $Jar = $latest.FullName
}
if (!(Test-Path -LiteralPath $Jar)) { throw "Echo Agent jar not found: $Jar" }
$jarPath = (Resolve-Path -LiteralPath $Jar).Path
$jarSlash = $jarPath -replace '\\', '/'

if ([string]::IsNullOrWhiteSpace($M2)) {
    $M2 = Join-Path $env:USERPROFILE '.m2\repository'
}
if (!(Test-Path -LiteralPath $M2)) { throw "Local m2 repository not found: $M2" }
$m2Root = (Resolve-Path -LiteralPath $M2).Path

$javaVersion = (& $java -version 2>&1 | Out-String)
if ($LASTEXITCODE -ne 0) { throw "Failed to run JBR java -version (exit=$LASTEXITCODE)" }
if ($javaVersion -notmatch 'JBR|JetBrains' -or $javaVersion -notmatch '"17\.') {
    throw "JBR 17 required, got: $($javaVersion.Trim())"
}
$javacVersion = (& $javac -version 2>&1 | Out-String)
if ($LASTEXITCODE -ne 0 -or $javacVersion -notmatch 'javac 17\.') {
    throw "javac 17 required, got: $($javacVersion.Trim())"
}

$dependencyRelPaths = @(
    'org\springframework\spring-webmvc\5.3.39\spring-webmvc-5.3.39.jar',
    'org\springframework\spring-web\5.3.39\spring-web-5.3.39.jar',
    'org\springframework\spring-jdbc\5.3.39\spring-jdbc-5.3.39.jar',
    'org\springframework\spring-tx\5.3.39\spring-tx-5.3.39.jar',
    'org\springframework\spring-aop\5.3.39\spring-aop-5.3.39.jar',
    'org\springframework\spring-context\5.3.39\spring-context-5.3.39.jar',
    'org\springframework\spring-expression\5.3.39\spring-expression-5.3.39.jar',
    'org\springframework\spring-core\5.3.39\spring-core-5.3.39.jar',
    'org\springframework\spring-jcl\5.3.39\spring-jcl-5.3.39.jar',
    'org\springframework\spring-beans\5.3.39\spring-beans-5.3.39.jar',
    'org\springframework\boot\spring-boot\2.7.18\spring-boot-2.7.18.jar',
    'org\apache\tomcat\embed\tomcat-embed-core\9.0.83\tomcat-embed-core-9.0.83.jar',
    'org\apache\tomcat\embed\tomcat-embed-el\9.0.83\tomcat-embed-el-9.0.83.jar',
    'org\apache\tomcat\embed\tomcat-embed-websocket\9.0.83\tomcat-embed-websocket-9.0.83.jar',
    'jakarta\annotation\jakarta.annotation-api\1.3.5\jakarta.annotation-api-1.3.5.jar',
    'org\mybatis\mybatis\3.5.17\mybatis-3.5.17.jar',
    'com\h2database\h2\2.1.214\h2-2.1.214.jar'
)
$dependencyJars = New-Object System.Collections.Generic.List[string]
foreach ($rel in $dependencyRelPaths) {
    $full = Join-Path $m2Root $rel
    if (!(Test-Path -LiteralPath $full -PathType Leaf)) {
        throw "Missing offline dependency (downloads are disabled): $full"
    }
    $dependencyJars.Add($full)
}
$m2Classpath = $dependencyJars -join ';'

$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$work = Join-Path ([IO.Path]::GetTempPath()) ("echo-spring0220-$stamp-" + [guid]::NewGuid().ToString('N').Substring(0, 8))
$classes = Join-Path $work 'classes'
New-Item -ItemType Directory -Force -Path $classes | Out-Null
$classesSlash = $classes -replace '\\', '/'
$compileClasspath = "$classes;$m2Classpath"
$utf8 = New-Object System.Text.UTF8Encoding($false)

function Write-Utf8([string]$path, [string]$text) {
    [IO.File]::WriteAllText($path, $text, $utf8)
}

function Compile-Java([string]$name) {
    $src = Join-Path $work "$name.java"
    $output = & $javac -proc:none -encoding UTF-8 -cp $compileClasspath -d $classes $src 2>&1
    $code = $LASTEXITCODE
    if ($code -ne 0) {
        throw "javac failed for $name.java (exit=$code):`n$($output -join "`n")"
    }
}

function Compile-JavaSources([string[]]$names) {
    $sources = @()
    foreach ($name in $names) {
        $sources += (Join-Path $work "$name.java")
    }
    $output = & $javac -proc:none -encoding UTF-8 -cp $compileClasspath -d $classes @sources 2>&1
    $code = $LASTEXITCODE
    if ($code -ne 0) {
        throw "javac failed for $($names -join ',').java (exit=$code):`n$($output -join "`n")"
    }
}

$mainSource = @'
package probe;
import org.springframework.context.annotation.*;
import org.springframework.web.servlet.config.annotation.EnableWebMvc;
import org.springframework.boot.web.servlet.context.AnnotationConfigServletWebServerApplicationContext;
import org.springframework.boot.web.embedded.tomcat.TomcatServletWebServerFactory;
import org.springframework.boot.web.servlet.ServletRegistrationBean;
import org.springframework.web.servlet.DispatcherServlet;
import org.springframework.jdbc.core.JdbcTemplate;
import org.springframework.jdbc.datasource.*;
import org.springframework.transaction.annotation.EnableTransactionManagement;
import org.apache.ibatis.session.*;
@org.springframework.context.annotation.Configuration @EnableWebMvc @EnableTransactionManagement(proxyTargetClass=true) @Import({Probe.class,Work.class})
public class Main {
 @Bean public javax.sql.DataSource ds(){return new DriverManagerDataSource("jdbc:h2:mem:test;DB_CLOSE_DELAY=-1","sa","");}
 @Bean public JdbcTemplate jdbc(){var j=new JdbcTemplate(ds());j.execute("create table logs(n int)");return j;}
 @Bean public DataSourceTransactionManager transactionManager(){return new DataSourceTransactionManager(ds());}
 @Bean public SqlSessionFactory factoryMb(){var conf=new org.apache.ibatis.session.Configuration(new org.apache.ibatis.mapping.Environment("local",new org.apache.ibatis.transaction.jdbc.JdbcTransactionFactory(),ds()));conf.addMapper(Dao.class);return new SqlSessionFactoryBuilder().build(conf);}
 @Bean public Dao dao(){return factoryMb().openSession(true).getMapper(Dao.class);}
 @Bean public TomcatServletWebServerFactory factory() throws Exception {
 var f=new TomcatServletWebServerFactory(0);f.setAddress(java.net.InetAddress.getByName("127.0.0.1"));return f;}
 @Bean public ServletRegistrationBean<DispatcherServlet> mvc(org.springframework.web.context.WebApplicationContext ctx){return new ServletRegistrationBean<>(new DispatcherServlet(ctx),"/");}
 public static void main(String[] args)throws Exception{
 var c=new AnnotationConfigServletWebServerApplicationContext(Main.class);
 System.out.println("PORT="+c.getWebServer().getPort());
 System.in.read();c.close();}
}
'@

$probeOriginal = @'
package probe;
import org.springframework.web.bind.annotation.*;
import org.springframework.beans.factory.annotation.Autowired;
@RestController public class Probe {
 @Autowired Work work;
 @Autowired Dao dao;
 @Autowired org.springframework.jdbc.core.JdbcTemplate j;
 @GetMapping("/base") public String base(){return "id="+System.identityHashCode(this);}
 @GetMapping("/tx") public String tx(){int n=j.queryForObject("select count(*) from logs",Integer.class);try{work.write();}catch(IllegalArgumentException e){}return "delta="+(j.queryForObject("select count(*) from logs",Integer.class)-n);}
 @GetMapping("/data") public String data(){return dao.read().toString();}
}
'@

$probeInjected = @'
package probe;
import org.springframework.web.bind.annotation.*;
import org.springframework.beans.factory.annotation.Autowired;
@RestController public class Probe {
 @Autowired Work work;
 @Autowired Dao dao;
 @Autowired org.springframework.jdbc.core.JdbcTemplate j;
 @Autowired private Bonus bonus;
 @GetMapping("/base") public String base(){return "id="+System.identityHashCode(this);}
 @GetMapping("/tx") public String tx(){int n=j.queryForObject("select count(*) from logs",Integer.class);try{work.write();}catch(IllegalArgumentException e){}return "delta="+(j.queryForObject("select count(*) from logs",Integer.class)-n);}
 @GetMapping("/data") public String data(){return dao.read().toString();}
 @GetMapping("/added") public String added(){return base()+"-"+bonus.value();}
}
'@

$probeWithMore = @'
package probe;
import org.springframework.web.bind.annotation.*;
import org.springframework.beans.factory.annotation.Autowired;
@RestController public class Probe {
 @Autowired Work work;
 @Autowired Dao dao;
 @Autowired org.springframework.jdbc.core.JdbcTemplate j;
 @Autowired private Bonus bonus;
 @GetMapping("/base") public String base(){return "id="+System.identityHashCode(this);}
 @GetMapping("/tx") public String tx(){int n=j.queryForObject("select count(*) from logs",Integer.class);try{work.write();}catch(IllegalArgumentException e){}return "delta="+(j.queryForObject("select count(*) from logs",Integer.class)-n);}
 @GetMapping("/data") public String data(){return dao.read().toString();}
 @GetMapping("/added") public String added(){return base()+"-"+bonus.value();}
 @GetMapping("/more") public String more(){return "query="+dao.more();}
}
'@

$workOriginal = @'
package probe; import org.springframework.transaction.annotation.Transactional; @org.springframework.stereotype.Service public class Work { @org.springframework.beans.factory.annotation.Autowired org.springframework.jdbc.core.JdbcTemplate j; @Transactional public void anchor(){} public void write(){j.update("insert into logs values(1)");throw new IllegalArgumentException();}}
'@

$workTransactional = @'
package probe; import org.springframework.transaction.annotation.Transactional; @org.springframework.stereotype.Service public class Work { @org.springframework.beans.factory.annotation.Autowired org.springframework.jdbc.core.JdbcTemplate j; @Transactional public void anchor(){} @Transactional public void write(){j.update("insert into logs values(1)");throw new IllegalArgumentException();}}
'@

$daoOriginal = @'
package probe; import org.apache.ibatis.annotations.*; public interface Dao { @Options(flushCache=Options.FlushCachePolicy.TRUE) @Select("select 101 as id, 77 as extra") Row read(); }
'@

$daoWithMore = @'
package probe; import org.apache.ibatis.annotations.*; public interface Dao { @Options(flushCache=Options.FlushCachePolicy.TRUE) @Select("select 101 as id, 77 as extra") Row read(); @Select("select 321") int more(); }
'@

$rowOriginal = @'
package probe; public class Row {public int id;public String toString(){return "id="+id;}}
'@

$rowWithExtra = @'
package probe; public class Row {public int id; public int extra; public String toString(){return "id="+id+" extra="+extra;}}
'@

$bonusSource = @'
package probe; @org.springframework.stereotype.Service public class Bonus {public String value(){return "bonus";}}
'@

$extraControllerSource = @'
package probe; import org.springframework.web.bind.annotation.*;@RestController public class ExtraController {private final Bonus bonus;public ExtraController(Bonus b){bonus=b;} @GetMapping("/fresh") public String fresh(){return "fresh-"+bonus.value();}}
'@

Write-Utf8 (Join-Path $work 'Main.java') $mainSource
Write-Utf8 (Join-Path $work 'Probe.java') $probeOriginal
Write-Utf8 (Join-Path $work 'Work.java') $workOriginal
Write-Utf8 (Join-Path $work 'Dao.java') $daoOriginal
Write-Utf8 (Join-Path $work 'Row.java') $rowOriginal
Compile-JavaSources @('Main', 'Probe', 'Work', 'Dao', 'Row')

$configPath = Join-Path $work 'agent.properties'
Write-Utf8 $configPath "mode=reload`nroot.0=$classesSlash`n"
$configSlash = $configPath -replace '\\', '/'
$statusPath = Join-Path $work 'status.json'
$stderrPath = Join-Path $work 'stderr.log'
$baseUrl = $null
$proc = $null
$stderrTask = $null
$initialPid = $null
$initialControllerId = $null
$exitCode = 0

function Read-Status([string]$path) {
    if (!(Test-Path -LiteralPath $path -PathType Leaf)) { return $null }
    try {
        $raw = [IO.File]::ReadAllText($path, $utf8)
        if ([string]::IsNullOrWhiteSpace($raw)) { return $null }
        return $raw | ConvertFrom-Json -ErrorAction Stop
    } catch { return $null }
}

function Wait-StatusCondition([scriptblock]$predicate, [string]$what, [int]$timeoutMs = 15000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        if ($proc.HasExited) { throw "Application exited while waiting for $what (exit=$($proc.ExitCode))" }
        $s = Read-Status $statusPath
        if ($null -ne $s -and (& $predicate $s)) { return $s }
        Start-Sleep -Milliseconds 50
    }
    $raw = if (Test-Path -LiteralPath $statusPath) { Get-Content -LiteralPath $statusPath -Raw -ErrorAction SilentlyContinue } else { '<missing>' }
    throw "Timed out waiting for $what. status.json=$raw"
}

function Wait-InitialReady([int]$timeoutMs = 15000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        if ($proc.HasExited) { throw "Application exited before status ready (exit=$($proc.ExitCode))" }
        $s = Read-Status $statusPath
        if ($null -ne $s -and [string]$s.pid -eq [string]$proc.Id -and [string]$s.state -eq 'ready') {
            return $s
        }
        Start-Sleep -Milliseconds 50
    }
    $raw = if (Test-Path -LiteralPath $statusPath) { Get-Content -LiteralPath $statusPath -Raw -ErrorAction SilentlyContinue } else { '<missing>' }
    throw "Timed out waiting for initial status ready with pid=$($proc.Id). status.json=$raw"
}

function Get-StatusSignature($s) {
    return "$([string]$s.updated_at)|$([string]$s.last_reload_at)|$([string]$s.reload_count)|$([string]$s.state)|$([string]$s.message)"
}

function Assert-Receipt($s, [string]$step) {
    if ([string]$s.pid -ne [string]$initialPid) {
        throw "$step changed pid: expected $initialPid got $($s.pid)"
    }
    if ([string]$s.state -ne 'reloaded') {
        throw "$step receipt state is not reloaded: $((($s | ConvertTo-Json -Compress -Depth 8)))"
    }
    if ($null -ne $s.pending_failures -and [int]$s.pending_failures -ne 0) {
        throw "$step receipt has pending_failures=$($s.pending_failures)"
    }
    if ($null -ne $s.pending_restart -and [bool]$s.pending_restart) {
        throw "$step receipt has pending_restart=true"
    }
    if ($null -ne $s.failures -and @($s.failures.PSObject.Properties).Count -gt 0) {
        throw "$step receipt has failures: $($s.failures | ConvertTo-Json -Compress)"
    }
    if ($proc.HasExited) { throw "$step application exited (exit=$($proc.ExitCode))" }
}

function Change-Class([string]$name, [string]$source, [string]$step) {
    $prev = Read-Status $statusPath
    if ($null -eq $prev) { throw "$step missing previous status.json" }
    $prevSig = Get-StatusSignature $prev
    $prevUpdated = if ($null -ne $prev.updated_at) { [long]$prev.updated_at } else { -1 }
    $prevMtime = (Get-Item -LiteralPath $statusPath).LastWriteTimeUtc
    Write-Utf8 (Join-Path $work "$name.java") $source
    Compile-Java $name
    $deadline = [DateTime]::UtcNow.AddSeconds(20)
    $next = $null
    while ([DateTime]::UtcNow -lt $deadline) {
        if ($proc.HasExited) { throw "$step application exited while waiting for reload (exit=$($proc.ExitCode))" }
        $s = Read-Status $statusPath
        if ($null -ne $s) {
            $sig = Get-StatusSignature $s
            $mtime = (Get-Item -LiteralPath $statusPath).LastWriteTimeUtc
            $freshTime = if ($null -ne $s.updated_at) { [long]$s.updated_at -gt $prevUpdated } else { $mtime -gt $prevMtime }
            if ($freshTime -or ($mtime -gt $prevMtime -and $sig -ne $prevSig)) {
                $next = $s
                break
            }
        }
        Start-Sleep -Milliseconds 50
    }
    if ($null -eq $next) {
        $raw = if (Test-Path -LiteralPath $statusPath) { Get-Content -LiteralPath $statusPath -Raw -ErrorAction SilentlyContinue } else { '<missing>' }
        throw "$step timed out waiting for reload receipt. status.json=$raw"
    }
    Assert-Receipt $next $step
    Write-Output "RELOAD_OK $step pid=$($next.pid) state=$($next.state) reload_count=$($next.reload_count)"
}

function Get-Endpoint([string]$path) {
    try {
        $r = Invoke-WebRequest -Uri "$baseUrl/$path" -NoProxy -SkipHttpErrorCheck -TimeoutSec 5
        return [pscustomobject]@{ Status = [int]$r.StatusCode; Content = [string]$r.Content }
    } catch {
        throw "GET /$path failed: $($_.Exception.Message)"
    }
}

function Assert-Endpoint([string]$path, [string]$expected, [string]$step) {
    $r = Get-Endpoint $path
    if ($r.Status -ne 200) {
        throw "$step GET /$path expected HTTP 200 got $($r.Status): $($r.Content)"
    }
    if ($r.Content -cne $expected) {
        throw "$step GET /$path expected '$expected' got '$($r.Content)'"
    }
    Write-Output "HTTP_OK $step /$path -> $($r.Status) $($r.Content)"
}

try {
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $java
    $psi.WorkingDirectory = $work
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $javaArgs = @(
        '-Dfile.encoding=UTF-8',
        '-Dspring.liveBeansView.mbeanDomain=probe',
        '-XX:+AllowEnhancedClassRedefinition',
        "-javaagent:$jarSlash=file:///$configSlash",
        '-cp',
        $compileClasspath,
        'probe.Main'
    )
    foreach ($arg in $javaArgs) { [void]$psi.ArgumentList.Add($arg) }
    $proc = [Diagnostics.Process]::Start($psi)
    $stderrTask = $proc.StandardError.ReadToEndAsync()

    $port = $null
    $lineTask = $proc.StandardOutput.ReadLineAsync()
    $startupDeadline = [DateTime]::UtcNow.AddSeconds(30)
    while ($null -eq $port) {
        if ($lineTask.Wait(200)) {
            $line = $lineTask.Result
            if ($null -eq $line) {
                throw "Application stdout closed before PORT (exited=$($proc.HasExited))"
            }
            if ($line.Trim() -match '^PORT=(\d+)$') {
                $port = [int]$Matches[1]
                break
            }
            $lineTask = $proc.StandardOutput.ReadLineAsync()
        } else {
            if ($proc.HasExited) { throw "Application exited before PORT (exit=$($proc.ExitCode))" }
            if ([DateTime]::UtcNow -gt $startupDeadline) { throw 'Timed out waiting for PORT from application' }
        }
    }
    if ($port -le 0) { throw "Invalid dynamic port: $port" }
    $baseUrl = "http://127.0.0.1:$port"
    Write-Output "APP_STARTED pid=$($proc.Id) port=$port work=$work"

    $initialPid = $proc.Id
    $ready = Wait-InitialReady
    if ([string]$ready.pid -ne [string]$initialPid) { throw "Initial status pid mismatch: expected $initialPid got $($ready.pid)" }
    Write-Output "STATUS_READY pid=$($ready.pid) state=$($ready.state)"

    $baseResult = Get-Endpoint 'base'
    if ($baseResult.Status -ne 200) { throw "Initial GET /base expected HTTP 200 got $($baseResult.Status): $($baseResult.Content)" }
    if ($baseResult.Content -notmatch '^id=(\d+)$') { throw "Initial GET /base unexpected body: '$($baseResult.Content)'" }
    $initialControllerId = $Matches[1]
    Write-Output "HTTP_OK initial /base -> 200 id=$initialControllerId"
    Assert-Endpoint 'tx' 'delta=1' 'initial'
    Assert-Endpoint 'data' 'id=101' 'initial'

    Change-Class 'Bonus' $bonusSource 'bonus-service'
    Change-Class 'ExtraController' $extraControllerSource 'extra-controller'
    Assert-Endpoint 'fresh' 'fresh-bonus' 'fresh-controller'

    Change-Class 'Probe' $probeInjected 'inject-bonus'
    Assert-Endpoint 'added' "id=$initialControllerId-bonus" 'inject-bonus'
    Assert-Endpoint 'base' "id=$initialControllerId" 'inject-bonus'

    Change-Class 'Work' $workTransactional 'tx-add'
    Assert-Endpoint 'tx' 'delta=0' 'tx-add'
    Change-Class 'Work' $workOriginal 'tx-remove'
    Assert-Endpoint 'tx' 'delta=1' 'tx-remove'

    Change-Class 'Row' $rowWithExtra 'entity-extra'
    Assert-Endpoint 'data' 'id=101 extra=77' 'entity-extra'

    Change-Class 'Dao' $daoWithMore 'mapper-more'
    Change-Class 'Probe' $probeWithMore 'mapper-endpoint'
    Assert-Endpoint 'more' 'query=321' 'mapper-endpoint'
    Assert-Endpoint 'data' 'id=101 extra=77' 'mapper-compat'
    Assert-Endpoint 'base' "id=$initialControllerId" 'mapper-compat'
    Assert-Endpoint 'fresh' 'fresh-bonus' 'mapper-compat'

    if ($proc.HasExited) { throw "Application exited before final assertion (exit=$($proc.ExitCode))" }
    if ([string]$proc.Id -ne [string]$initialPid) { throw 'Application pid changed' }
    $final = Read-Status $statusPath
    if ($null -eq $final) { throw 'Missing final status.json' }
    Assert-Receipt $final 'final'
    Write-Output "PASS spring0220 pid=$($proc.Id) controller_id=$initialControllerId"
} catch {
    $exitCode = 1
    $where = if ($_.InvocationInfo -and $_.InvocationInfo.ScriptLineNumber) { " (line $($_.InvocationInfo.ScriptLineNumber))" } else { '' }
    Write-Output "FAIL: $($_.Exception.Message)$where"
} finally {
    if ($null -ne $proc) {
        try {
            if (!$proc.HasExited) {
                try { $proc.StandardInput.Close() } catch { }
                if (!$proc.WaitForExit(5000)) {
                    try { $proc.Kill() } catch { }
                    [void]$proc.WaitForExit(3000)
                }
            }
        } catch { }
    }
    if ($null -ne $stderrTask) {
        try {
            $stderrText = $stderrTask.Result
            if ($null -eq $stderrText) { $stderrText = '' }
            Write-Utf8 $stderrPath $stderrText
            if ($exitCode -ne 0 -and $stderrText.Length -gt 0) {
                $hits = $stderrText.Split("`n") | Select-String 'Exception|Caused by|failed' | Select-Object -First 8
                if ($hits) { Write-Output ("STDERR_HINT: " + (($hits | ForEach-Object { $_.Line.Trim() }) -join ' | ')) }
            }
        } catch { }
    }
}
exit $exitCode
