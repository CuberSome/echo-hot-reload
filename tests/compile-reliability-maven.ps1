param(
    [string]$WorkDir = ''
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($WorkDir)) { $WorkDir = Join-Path $repo 'target\compile-reliability-maven' }
$utf8 = New-Object Text.UTF8Encoding($false)
function Write-Utf8([string]$path, [string]$text) {
    $dir = Split-Path -Parent $path
    if ($dir -and !(Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    [IO.File]::WriteAllText($path, $text, $utf8)
}
function Get-Sha256([string]$path) {
    $sha = [Security.Cryptography.SHA256]::Create()
    try { return ([BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($path)))).Replace('-', '').ToLowerInvariant() }
    finally { $sha.Dispose() }
}
function Invoke-Mvn([string[]]$mvnArgs, [string]$tag) {
    $out = Join-Path $WorkDir "$tag.out.log"
    $err = Join-Path $WorkDir "$tag.err.log"
    $mvn = (Get-Command mvn.cmd -ErrorAction SilentlyContinue).Source
    if (!$mvn) { $mvn = (Get-Command mvn -ErrorAction SilentlyContinue).Source }
    if (!$mvn) { throw 'mvn not found on PATH' }
    $p = Start-Process -FilePath $mvn -ArgumentList $mvnArgs -WorkingDirectory $WorkDir -RedirectStandardOutput $out -RedirectStandardError $err -PassThru -WindowStyle Hidden
    if (!$p.WaitForExit(180000)) { try { $p.Kill() } catch {}; throw "mvn $tag timed out" }
    $text = (Get-Content -LiteralPath $out -Raw -ErrorAction SilentlyContinue) + "`n" + (Get-Content -LiteralPath $err -Raw -ErrorAction SilentlyContinue)
    $ok = $text -match 'BUILD SUCCESS'
    Write-Host ("MVN_{0}_STATUS={1}" -f $tag.ToUpper(), $(if ($ok) { 'SUCCESS' } else { 'FAILURE' }))
    return $ok
}

if (Test-Path -LiteralPath $WorkDir) { Remove-Item -LiteralPath $WorkDir -Recurse -Force }
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null

Write-Utf8 (Join-Path $WorkDir 'pom.xml') @'
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>echo.fixture</groupId>
  <artifactId>agg</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <modules>
    <module>common</module>
    <module>app</module>
    <module>resources-only</module>
  </modules>
  <properties>
    <maven.compiler.source>8</maven.compiler.source>
    <maven.compiler.target>8</maven.compiler.target>
  </properties>
  <build>
    <pluginManagement>
      <plugins>
        <plugin>
          <groupId>org.apache.maven.plugins</groupId>
          <artifactId>maven-compiler-plugin</artifactId>
          <version>3.11.0</version>
        </plugin>
      </plugins>
    </pluginManagement>
  </build>
</project>
'@
Write-Utf8 (Join-Path $WorkDir 'common\pom.xml') @'
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <parent><groupId>echo.fixture</groupId><artifactId>agg</artifactId><version>1.0</version></parent>
  <artifactId>common</artifactId>
</project>
'@
Write-Utf8 (Join-Path $WorkDir 'app\pom.xml') @'
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <parent><groupId>echo.fixture</groupId><artifactId>agg</artifactId><version>1.0</version></parent>
  <artifactId>app</artifactId>
  <dependencies>
    <dependency><groupId>echo.fixture</groupId><artifactId>common</artifactId><version>1.0</version></dependency>
  </dependencies>
</project>
'@
Write-Utf8 (Join-Path $WorkDir 'resources-only\pom.xml') @'
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <parent><groupId>echo.fixture</groupId><artifactId>agg</artifactId><version>1.0</version></parent>
  <artifactId>resources-only</artifactId>
</project>
'@
Write-Utf8 (Join-Path $WorkDir 'common\src\main\java\demo\common\Util.java') 'package demo.common; public class Util { public static int value() { return 7; } }'
Write-Utf8 (Join-Path $WorkDir 'app\src\main\java\demo\app\App.java') 'package demo.app; public class App { public static int value() { return demo.common.Util.value(); } }'
Write-Utf8 (Join-Path $WorkDir 'app\src\main\resources\app.properties') 'name=app'
Write-Utf8 (Join-Path $WorkDir 'resources-only\src\main\resources\only.properties') 'only=resources'

if (!(Invoke-Mvn @('-o', '-DskipTests', 'compile') 'initial')) { throw 'initial maven compile failed' }
$appClass = Join-Path $WorkDir 'app\target\classes\demo\app\App.class'
$commonClass = Join-Path $WorkDir 'common\target\classes\demo\common\Util.class'
if (!(Test-Path -LiteralPath $appClass) -or !(Test-Path -LiteralPath $commonClass)) { throw 'initial classes missing' }
$commonHashBefore = Get-Sha256 $commonClass
$statusDir = Join-Path $WorkDir 'app\target\maven-status\maven-compiler-plugin\compile\default-compile'
if (!(Test-Path -LiteralPath (Join-Path $statusDir 'inputFiles.lst'))) { throw 'maven incremental state missing' }
Write-Output 'MAVEN_BASELINE_OK compiler_plugin=3.11.0 incremental_state_present=true'

# Residual incremental state + lost class: plugin only backs up/empties the abnormal module's
# maven-status lists and invokes serial Maven with useIncrementalCompilation=false.
Remove-Item -LiteralPath $appClass
Write-Output ("MAVEN_LOST_CLASS_OK exists={0}" -f (Test-Path -LiteralPath $appClass))
foreach ($name in @('inputFiles.lst', 'createdFiles.lst')) {
    $file = Join-Path $statusDir $name
    if (Test-Path -LiteralPath $file) {
        Copy-Item -LiteralPath $file -Destination "$file.echo-repair-backup" -Force
        Write-Utf8 $file ''
    }
}
if (!(Invoke-Mvn @('-o', '-DskipTests', '-pl', 'app', '-am', 'compile') 'repair')) { throw 'repair maven compile failed' }
if (!(Test-Path -LiteralPath $appClass)) { throw 'repair did not restore missing App.class with residual state' }
$commonHashAfter = Get-Sha256 $commonClass
if ($commonHashBefore -ne $commonHashAfter) { throw 'repair changed unrelated common artifacts' }
if ((Get-Item -LiteralPath (Join-Path $statusDir 'inputFiles.lst')).Length -le 0) { throw 'maven did not regenerate incremental state' }
Write-Output 'MAVEN_REPAIR_RESTORE_OK app_class_restored=true unrelated_common_unchanged=true backup_present=true'

# Failure then retry: break source, repair fails and leaves abnormal state detectable; fix and retry succeeds.
$appSource = Join-Path $WorkDir 'app\src\main\java\demo\app\App.java'
Remove-Item -LiteralPath $appClass
Write-Utf8 $appSource 'package demo.app; public class App { this is invalid }'
$failed = Invoke-Mvn @('-o', '-DskipTests', '-pl', 'app', '-am', 'compile') 'repairfail'
if ($failed -or (Test-Path -LiteralPath $appClass)) { throw 'broken source should fail and not produce class' }
Write-Output 'MAVEN_REPAIR_FAILURE_OK false_success=false retry_available=true'
Write-Utf8 $appSource 'package demo.app; public class App { public static int value() { return demo.common.Util.value(); } }'
if (!(Invoke-Mvn @('-o', '-DskipTests', '-pl', 'app', '-am', 'compile') 'retry')) { throw 'retry maven compile failed' }
if (!(Test-Path -LiteralPath $appClass)) { throw 'retry did not restore App.class' }
Write-Output 'MAVEN_REPAIR_RETRY_OK app_class_restored=true'
Write-Output 'COMPILE_RELIABILITY_MAVEN_PASS'
