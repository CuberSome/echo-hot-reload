param(
    [string]$WorkDir = ''
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($WorkDir)) { $WorkDir = Join-Path $repo 'target\stale-package-maven' }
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
function Get-Mvn {
    $mvn = (Get-Command mvn.cmd -ErrorAction SilentlyContinue).Source
    if (!$mvn) { $mvn = (Get-Command mvn -ErrorAction SilentlyContinue).Source }
    if (!$mvn) { throw 'mvn not found on PATH' }
    return $mvn
}
function Invoke-Mvn([string[]]$mvnArgs, [string]$tag) {
    $out = Join-Path $WorkDir "$tag.out.log"
    $err = Join-Path $WorkDir "$tag.err.log"
    $allArgs = @('-s', (Join-Path $WorkDir 'offline-settings.xml')) + $mvnArgs
    $p = Start-Process -FilePath (Get-Mvn) -ArgumentList $allArgs -WorkingDirectory $WorkDir -RedirectStandardOutput $out -RedirectStandardError $err -PassThru -WindowStyle Hidden
    if (!$p.WaitForExit(180000)) { try { $p.Kill() } catch {}; throw "mvn $tag timed out" }
    $text = (Get-Content -LiteralPath $out -Raw -ErrorAction SilentlyContinue) + "`n" + (Get-Content -LiteralPath $err -Raw -ErrorAction SilentlyContinue)
    $ok = $text -match 'BUILD SUCCESS'
    Write-Host ("MVN_{0}_STATUS={1}" -f $tag.ToUpper(), $(if ($ok) { 'SUCCESS' } else { 'FAILURE' }))
    return $ok
}
function Invoke-JavaJar([string]$jar, [string]$tag) {
    $out = Join-Path $WorkDir "$tag.out.log"
    $err = Join-Path $WorkDir "$tag.err.log"
    foreach ($f in @($out, $err)) { if (Test-Path -LiteralPath $f) { Remove-Item -LiteralPath $f -Force } }
    $p = Start-Process -FilePath 'java' -ArgumentList @('-jar', $jar) -WorkingDirectory $WorkDir -RedirectStandardOutput $out -RedirectStandardError $err -PassThru -WindowStyle Hidden
    if (!$p.WaitForExit(120000)) { try { $p.Kill() } catch {}; throw "java $tag timed out" }
    $text = (Get-Content -LiteralPath $out -Raw -ErrorAction SilentlyContinue) + "`n" + (Get-Content -LiteralPath $err -Raw -ErrorAction SilentlyContinue)
    return [pscustomobject]@{ ExitCode = $p.ExitCode; Text = $text }
}
function Test-JarEntry([string]$jar, [string]$entry) {
    $jarExe = (Get-Command jar -ErrorAction SilentlyContinue).Source
    if (!$jarExe) { throw 'jar tool not found on PATH' }
    $listFile = Join-Path $WorkDir 'jar-entries.txt'
    $p = Start-Process -FilePath $jarExe -ArgumentList @('tf', $jar) -WorkingDirectory $WorkDir -RedirectStandardOutput $listFile -PassThru -WindowStyle Hidden
    if (!$p.WaitForExit(60000)) { try { $p.Kill() } catch {}; throw 'jar tf timed out' }
    $list = Get-Content -LiteralPath $listFile -ErrorAction SilentlyContinue
    return ($list -contains $entry)
}

if (Test-Path -LiteralPath $WorkDir) { Remove-Item -LiteralPath $WorkDir -Recurse -Force }
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null
Write-Utf8 (Join-Path $WorkDir 'offline-settings.xml') '<settings><mirrors><mirror><id>alimaven</id><mirrorOf>dummy-no-repo</mirrorOf><url>https://maven.aliyun.com/repository/public</url></mirror></mirrors><profiles><profile><id>offline-repos</id><repositories><repository><id>alimaven</id><url>https://maven.aliyun.com/repository/public</url><releases><enabled>true</enabled></releases><snapshots><enabled>true</enabled></snapshots></repository></repositories><pluginRepositories><pluginRepository><id>alimaven</id><url>https://maven.aliyun.com/repository/public</url><releases><enabled>true</enabled></releases><snapshots><enabled>true</enabled></snapshots></pluginRepository></pluginRepositories></profile></profiles><activeProfiles><activeProfile>offline-repos</activeProfile></activeProfiles></settings>'

Write-Utf8 (Join-Path $WorkDir 'pom.xml') @'
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>org.springframework.boot</groupId>
    <artifactId>spring-boot-starter-parent</artifactId>
    <version>2.7.18</version>
    <relativePath/>
  </parent>
  <groupId>echo.fixture</groupId>
  <artifactId>agg</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <modules>
    <module>common</module>
    <module>app</module>
  </modules>
  <properties>
    <java.version>17</java.version>
  </properties>
</project>
'@
Write-Utf8 (Join-Path $WorkDir 'common\pom.xml') @'
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>echo.fixture</groupId>
    <artifactId>agg</artifactId>
    <version>1.0</version>
  </parent>
  <artifactId>common</artifactId>
  <build>
    <plugins>
      <plugin>
        <groupId>org.apache.maven.plugins</groupId>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.1.2</version>
      </plugin>
    </plugins>
  </build>
</project>
'@
Write-Utf8 (Join-Path $WorkDir 'app\pom.xml') @'
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>echo.fixture</groupId>
    <artifactId>agg</artifactId>
    <version>1.0</version>
  </parent>
  <artifactId>app</artifactId>
  <dependencies>
    <dependency>
      <groupId>echo.fixture</groupId>
      <artifactId>common</artifactId>
      <version>1.0</version>
    </dependency>
    <dependency>
      <groupId>org.springframework.boot</groupId>
      <artifactId>spring-boot-starter</artifactId>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <groupId>org.apache.maven.plugins</groupId>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.1.2</version>
      </plugin>
      <plugin>
        <groupId>org.springframework.boot</groupId>
        <artifactId>spring-boot-maven-plugin</artifactId>
      </plugin>
    </plugins>
  </build>
</project>
'@
Write-Utf8 (Join-Path $WorkDir 'common\src\main\java\demo\common\Util.java') 'package demo.common; public class Util { public static String value() { return "ok"; } }'
$sourceRel = 'app\src\main\java\org\dromara\oaV2\service\templateConstruction\impl\TemplateConstructionServiceImpl.java'
$source = Join-Path $WorkDir $sourceRel
$oldClass = Join-Path $WorkDir 'app\target\classes\org\dromara\oaV2\service\templateConstruction\impl\TemplateConstructionServiceImpl.class'
$newClass = Join-Path $WorkDir 'app\target\classes\org\dromara\system\service\impl\TemplateConstructionServiceImpl.class'
$oldEntry = 'BOOT-INF/classes/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.class'
$newEntry = 'BOOT-INF/classes/org/dromara/system/service/impl/TemplateConstructionServiceImpl.class'
$oldPackage = 'org.dromara.oaV2.service.templateConstruction.impl'
$newPackage = 'org.dromara.system.service.impl'
$oldSourceText = "package $oldPackage;`n@org.springframework.stereotype.Service`npublic class TemplateConstructionServiceImpl { public String value() { return demo.common.Util.value() + `"old`"; } }`n"
$newSourceText = "package $newPackage;`n@org.springframework.stereotype.Service`npublic class TemplateConstructionServiceImpl { public String value() { return demo.common.Util.value() + `"new`"; } }`n"
Write-Utf8 $source $oldSourceText
Write-Utf8 (Join-Path $WorkDir 'app\src\main\java\runner\BeanCheck.java') @'
package runner;
import java.util.*;
import org.springframework.boot.SpringApplication;
import org.springframework.boot.WebApplicationType;
import org.springframework.boot.autoconfigure.SpringBootApplication;
import org.springframework.context.ConfigurableApplicationContext;
import org.springframework.stereotype.Service;
@SpringBootApplication(scanBasePackages = "org.dromara")
public class BeanCheck {
    public static void main(String[] args) {
        SpringApplication app = new SpringApplication(BeanCheck.class);
        app.setWebApplicationType(WebApplicationType.NONE);
        try (ConfigurableApplicationContext ctx = app.run(args)) {
            Map<String, Object> beans = ctx.getBeansWithAnnotation(Service.class);
            List<String> rows = new ArrayList<>();
            for (Map.Entry<String, Object> e : beans.entrySet()) {
                rows.add(e.getKey() + "=" + e.getValue().getClass().getName());
            }
            Collections.sort(rows);
            System.out.println("BEANS=" + String.join(",", rows));
        }
    }
}
'@

# Baseline: old package class builds, packages and registers exactly one bean.
if (!(Invoke-Mvn @('-o', '-DskipTests', '-Dmaven.test.skip=true', 'package') 'baseline')) { throw 'baseline maven package failed' }
$jar = Join-Path $WorkDir 'app\target\app-1.0.jar'
if (!(Test-Path -LiteralPath $jar) -or !(Test-Path -LiteralPath $oldClass)) { throw 'baseline jar/old class missing' }
$baselineRun = Invoke-JavaJar $jar 'baseline-run'
$expectedBaseline = "BEANS=templateConstructionServiceImpl=" + $oldPackage + ".TemplateConstructionServiceImpl"
if ($baselineRun.Text -notmatch [regex]::Escape($expectedBaseline)) {
    throw "baseline bean output unexpected: $($baselineRun.Text)"
}
Write-Output 'STALE_BASELINE_OK beans=1 class=old'
$oldClassBytes = [IO.File]::ReadAllBytes($oldClass)
$oldClassHash = Get-Sha256 $oldClass
$commonClass = Join-Path $WorkDir 'common\target\classes\demo\common\Util.class'
$commonHash = Get-Sha256 $commonClass

# Reproduce the real OA situation: same source path now declares the new package.
Write-Utf8 $source $newSourceText
if (!(Invoke-Mvn @('-o', '-DskipTests', 'compile') 'changed')) { throw 'changed-package compile failed' }
if (!(Test-Path -LiteralPath $newClass)) { throw 'new declared package class missing after compile' }
if (!(Test-Path -LiteralPath $oldClass)) {
    # Maven compiler removed the old output in this environment; restore the exact old class to reproduce both classes coexisting.
    $oldDir = Split-Path -Parent $oldClass
    if (!(Test-Path -LiteralPath $oldDir)) { New-Item -ItemType Directory -Force -Path $oldDir | Out-Null }
    [IO.File]::WriteAllBytes($oldClass, $oldClassBytes)
}
Write-Output 'STALE_REPRO_CLASSES_OK old_and_new=true'

# Packaging without cleanup leaves the stale class in target/classes and in the fat jar.
if (!(Invoke-Mvn @('-o', '-DskipTests', '-Dmaven.test.skip=true', 'package') 'dirty-package')) { throw 'dirty package failed' }
if (!(Test-JarEntry $jar $oldEntry) -or !(Test-JarEntry $jar $newEntry)) { throw 'dirty jar must contain both old and new classes' }
$dirtyRun = Invoke-JavaJar $jar 'dirty-run'
if ($dirtyRun.Text -notmatch 'ConflictingBeanDefinitionException|Invalid bean definition|already exists') {
    throw "dirty jar failure is not duplicate bean: $($dirtyRun.Text)"
}
Write-Output 'STALE_DUPLICATE_BEAN_REPRO_OK jar_contains_old_and_new=true'

# Host directly running the base repair-clean config must not clean anything:
# base args carry no goal (only side-effect-free parameters like -DskipTests).
if (Invoke-Mvn @('-o', '-DskipTests') 'direct-base') { throw 'base config without goal must not succeed' }
if (!(Test-Path -LiteralPath $oldClass) -or !(Test-Path -LiteralPath $newClass)) { throw 'base direct run must not clean module target' }
if (!(Test-Path -LiteralPath $commonClass) -or (Get-Sha256 $commonClass) -ne $commonHash) { throw 'base direct run must not touch unrelated common target' }
Write-Output 'STALE_DIRECT_BASE_NO_CLEAN_OK old_and_new_present=true common_unchanged=true'

# Restricted module-level repair: backup old class, then clean ONLY confirmed migrated module app.
$backup = Join-Path $WorkDir '.echo-agent\repair-backup\app\target\classes\org\dromara\oaV2\service\templateConstruction\impl\TemplateConstructionServiceImpl.class.hex'
$hex = -join ($oldClassBytes | ForEach-Object { $_.ToString('x2') })
Write-Utf8 $backup $hex
$backupBytes = New-Object byte[] ($hex.Length / 2)
for ($i = 0; $i -lt $backupBytes.Length; $i++) { $backupBytes[$i] = [Convert]::ToByte($hex.Substring($i * 2, 2), 16) }
$restoredBackup = Join-Path $WorkDir 'repair-backup-check.class'
[IO.File]::WriteAllBytes($restoredBackup, $backupBytes)
if ((Get-Sha256 $restoredBackup) -ne $oldClassHash) { throw 'stale class backup hash mismatch' }
Write-Output "STALE_BACKUP_OK sha256=$oldClassHash"

if (!(Invoke-Mvn @('-o', '-DskipTests', '-pl', 'app', 'clean') 'repair-clean')) { throw 'restricted module clean failed' }
if (Test-Path -LiteralPath $oldClass) { throw 'old class still present after restricted module clean' }
if (Test-Path -LiteralPath $newClass) { throw 'app classes should be cleared by restricted module clean' }
if (!(Test-Path -LiteralPath $commonClass) -or (Get-Sha256 $commonClass) -ne $commonHash) { throw 'restricted clean changed unrelated common target' }
Write-Output 'STALE_RESTRICTED_CLEAN_OK old_removed=true common_unchanged=true'

# Reproduce the old flaw: clean compile with -pl but without -am fails when dependency is not installed.
$installedCommon = Join-Path $env:USERPROFILE '.m2\repository\echo\fixture\common\1.0'
if (!(Test-Path -LiteralPath $installedCommon)) {
    if (Invoke-Mvn @('-o', '-DskipTests', '-pl', 'app', 'clean', 'compile') 'old-clean-compile') {
        throw 'expected clean compile -pl without -am to fail without installed common dependency'
    }
    if (Test-Path -LiteralPath $newClass) { throw 'failed clean compile without -am should not produce app class' }
    Write-Output 'STALE_OLD_CLEAN_COMPILE_FAILED_OK missing_dependency=true'
} else {
    Write-Output 'STALE_OLD_CLEAN_COMPILE_SKIPPED common_already_installed=true'
}

# Then run the normal repair build: -pl abnormal module -am rebuilds dependencies too.
if (!(Invoke-Mvn @('-o', '-DskipTests', '-pl', 'app', '-am', 'compile') 'repair-rebuild')) { throw 'normal repair compile with -am failed' }
if (Test-Path -LiteralPath $oldClass) { throw 'old class reappeared after normal repair compile' }
if (!(Test-Path -LiteralPath $newClass)) { throw 'new class missing after normal repair compile' }
if (!(Test-Path -LiteralPath $commonClass) -or (Get-Sha256 $commonClass) -ne $commonHash) { throw 'normal repair compile changed unrelated common target' }
Write-Output 'STALE_NORMAL_REBUILD_WITH_AM_OK new_present=true old_absent=true'

if (!(Invoke-Mvn @('-o', '-DskipTests', '-Dmaven.test.skip=true', '-pl', 'app', '-am', 'package') 'fixed-package')) { throw 'fixed package failed' }
if ((Test-JarEntry $jar $oldEntry) -or !(Test-JarEntry $jar $newEntry)) { throw 'fixed jar must contain only new class' }
$fixedRun = Invoke-JavaJar $jar 'fixed-run'
$expected = "BEANS=templateConstructionServiceImpl=" + $newPackage + ".TemplateConstructionServiceImpl"
if ($fixedRun.Text -notmatch [regex]::Escape($expected)) { throw "fixed beans unexpected: $($fixedRun.Text)" }
if ($fixedRun.Text -match [regex]::Escape($oldPackage)) { throw "old package bean still registered: $($fixedRun.Text)" }
Write-Output "STALE_FIXED_BEAN_OK beans=1 class=new jar_only_new=true"
Write-Output 'STALE_PACKAGE_MAVEN_PASS'
