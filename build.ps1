$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Push-Location $PSScriptRoot
$distBackup = $null
$hadDist = $false
$distMoved = $false
try {
    $manifest = Get-Content -LiteralPath 'plugin.toml' -Raw
    if ($manifest -notmatch '(?m)^version\s*=\s*"([^"]+)"\s*$') {
        throw 'Could not read plugin version from plugin.toml'
    }
    $version = $Matches[1]
    $sha256 = {
        param([string]$Path)
        (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
    }
    $stamp = Get-Date -Format 'yyyyMMdd-HHmmss-fff'

    $agentBuild = Join-Path $PSScriptRoot 'target/agent-build'
    if (Test-Path -LiteralPath $agentBuild) {
        $oldAgentBuild = Join-Path $PSScriptRoot "target/agent-build-prev-$stamp-$PID"
        Move-Item -LiteralPath $agentBuild -Destination $oldAgentBuild -Force
    }
    New-Item -ItemType Directory -Force -Path (Join-Path $agentBuild 'classes') | Out-Null
    & javac --release 8 -encoding UTF-8 -d (Join-Path $agentBuild 'classes') 'agent/src/main/java/dev/echo/agent/EchoAgent.java' 'agent/src/main/java/dev/echo/agent/EchoCompiler.java' 'agent/src/main/java/dev/echo/agent/SpringChanges.java' 'agent/src/main/java/dev/echo/agent/TransactionChanges.java' 'agent/src/main/java/dev/echo/agent/MyBatisChanges.java'
    if ($LASTEXITCODE -ne 0) { throw 'Echo Agent compilation failed (build requires JDK 9+)' }
    $agentManifest = "Manifest-Version: 1.0`r`nPremain-Class: dev.echo.agent.EchoAgent`r`nCan-Redefine-Classes: true`r`n`r`n"
    $manifestPath = Join-Path $agentBuild 'MANIFEST.MF'
    [IO.File]::WriteAllText($manifestPath, $agentManifest, [Text.Encoding]::ASCII)
    $fixedTime = [datetime]::SpecifyKind([datetime]'2026-01-01T00:00:00', [DateTimeKind]::Utc)
    (Get-Item -LiteralPath $manifestPath).LastWriteTimeUtc = $fixedTime
    $classesDir = Join-Path $agentBuild 'classes'
    Get-ChildItem -LiteralPath $classesDir -Recurse -Force | ForEach-Object { $_.LastWriteTimeUtc = $fixedTime }
    (Get-Item -LiteralPath $classesDir).LastWriteTimeUtc = $fixedTime
    $agentJar = Join-Path $agentBuild 'echo-agent.jar'
    & jar cfm $agentJar $manifestPath -C $classesDir .
    if ($LASTEXITCODE -ne 0) { throw 'Echo Agent JAR packaging failed' }

    # Windows 下旧 dist/echo-agent.jar 可能被宿主进程占用：先完整备份旧 dist；
    # 优先原地更新，失败则尝试整体移走旧 dist 目录后重建；都不行则恢复旧 dist 并失败，绝不回落旧 Agent。
    if (Test-Path -LiteralPath 'dist') {
        $hadDist = $true
        $distBackup = Join-Path $PSScriptRoot "target/build-dist-backup-$stamp-$PID"
        New-Item -ItemType Directory -Force -Path $distBackup | Out-Null
        Get-ChildItem -LiteralPath 'dist' -Force | Copy-Item -Destination $distBackup -Recurse -Force
    }
    New-Item -ItemType Directory -Force -Path 'dist' | Out-Null
    try {
        Copy-Item -LiteralPath $agentJar -Destination 'dist/echo-agent.jar' -Force
        if ((& $sha256 'dist/echo-agent.jar') -ne (& $sha256 $agentJar)) {
            throw 'dist/echo-agent.jar 写入后哈希与新构建不一致'
        }
    } catch {
        if (!$hadDist) { throw }
        $movedOld = Join-Path $PSScriptRoot "target/build-dist-moved-$stamp-$PID"
        try {
            Move-Item -LiteralPath 'dist' -Destination $movedOld -Force -ErrorAction Stop
        } catch {
            throw "无法可靠更新 dist/echo-agent.jar（文件被占用或权限不足）：$($_.Exception.Message)"
        }
        $distMoved = $true
        Remove-Item -LiteralPath $distBackup -Recurse -Force -ErrorAction SilentlyContinue
        $distBackup = $movedOld
        New-Item -ItemType Directory -Force -Path 'dist' | Out-Null
        Copy-Item -LiteralPath $agentJar -Destination 'dist/echo-agent.jar' -Force
        if ((& $sha256 'dist/echo-agent.jar') -ne (& $sha256 $agentJar)) {
            throw 'dist/echo-agent.jar 写入后哈希与新构建不一致'
        }
    }

    rustup target add wasm32-wasip2
    if ($LASTEXITCODE -ne 0) { throw 'Could not install wasm32-wasip2 target' }

    cargo test --locked
    if ($LASTEXITCODE -ne 0) { throw 'Rust checks failed' }

    cargo build --locked --release --target wasm32-wasip2
    if ($LASTEXITCODE -ne 0) { throw 'WASM build failed' }

    $targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $PSScriptRoot 'target' }
    $wasm = Join-Path $targetDir 'wasm32-wasip2/release/openidea_jrebel_integration.wasm'
    if (!(Test-Path -LiteralPath $wasm)) { throw "Build output not found: $wasm" }

    Copy-Item -LiteralPath $wasm -Destination 'dist/plugin.wasm' -Force
    Copy-Item -LiteralPath 'vendor/openidea-plugin/LICENSE' -Destination 'dist/OPENIDEA-SDK-LICENSE' -Force
    if ((& $sha256 'dist/plugin.wasm') -ne (& $sha256 $wasm)) {
        throw 'dist/plugin.wasm 写入后哈希与构建输出不一致'
    }

    $releaseDir = Join-Path $PSScriptRoot 'release'
    New-Item -ItemType Directory -Force -Path $releaseDir | Out-Null
    $zip = Join-Path $releaseDir "echo-hot-reload-$version.zip"
    $package = Join-Path $releaseDir "echo-hot-reload-$version.oiplugin"
    Remove-Item -LiteralPath $zip -Force -ErrorAction SilentlyContinue
    Compress-Archive -LiteralPath 'plugin.toml', 'settings.schema.json', 'icons', 'dist', 'README.md', 'CHANGELOG.md', 'VERIFICATION.md', 'docs', 'THIRD_PARTY_NOTICES.md' -DestinationPath $zip -Force
    Move-Item -LiteralPath $zip -Destination $package -Force
    # 保留全部历史产物（旧 .oiplugin 与旧 echo-agent.jar），仅新增本版本产物。
    $releaseAgent = Join-Path $releaseDir "echo-agent-$version.jar"
    Copy-Item -LiteralPath 'dist/echo-agent.jar' -Destination $releaseAgent -Force

    $agentSha = & $sha256 'dist/echo-agent.jar'
    if ((& $sha256 $releaseAgent) -ne $agentSha) {
        throw "release/echo-agent-$version.jar 哈希与 dist/echo-agent.jar 不一致"
    }
    $wasmBytes = [IO.File]::ReadAllBytes((Join-Path $PSScriptRoot 'dist/plugin.wasm'))
    $agentBytes = [IO.File]::ReadAllBytes((Join-Path $PSScriptRoot 'dist/echo-agent.jar'))
    $embeddedAt = -1
    for ($i = 0; $i -le $wasmBytes.Length - $agentBytes.Length; $i++) {
        if ($wasmBytes[$i] -ne $agentBytes[0]) { continue }
        $same = $true
        for ($j = 1; $j -lt $agentBytes.Length; $j++) {
            if ($wasmBytes[$i + $j] -ne $agentBytes[$j]) { $same = $false; break }
        }
        if ($same) { $embeddedAt = $i; break }
    }
    if ($embeddedAt -lt 0) {
        throw 'dist/plugin.wasm 未内嵌当前 dist/echo-agent.jar（旧 wasm 未更新）'
    }

    $packageCheck = Join-Path $PSScriptRoot 'target/build-package-check'
    $packageZip = Join-Path $PSScriptRoot 'target/build-package-check.zip'
    if (Test-Path -LiteralPath $packageCheck) { Remove-Item -LiteralPath $packageCheck -Recurse -Force }
    Copy-Item -LiteralPath $package -Destination $packageZip -Force
    Expand-Archive -LiteralPath $packageZip -DestinationPath $packageCheck -Force
    Remove-Item -LiteralPath $packageZip -Force
    if ((& $sha256 (Join-Path $packageCheck 'dist/plugin.wasm')) -ne (& $sha256 'dist/plugin.wasm')) {
        throw '安装包内 dist/plugin.wasm 与工作区 dist/plugin.wasm 不一致'
    }
    if ((& $sha256 (Join-Path $packageCheck 'dist/echo-agent.jar')) -ne $agentSha) {
        throw '安装包内 dist/echo-agent.jar 与工作区 dist/echo-agent.jar 不一致'
    }
    Write-Output "Package created: $package"
    Write-Output "Echo Agent SHA256: $agentSha"
    Write-Output "Plugin WASM SHA256: $( & $sha256 'dist/plugin.wasm' )"
} catch {
    if ($distBackup -and (Test-Path -LiteralPath $distBackup)) {
        if ($distMoved) {
            if (Test-Path -LiteralPath 'dist') {
                Remove-Item -LiteralPath 'dist' -Recurse -Force -ErrorAction SilentlyContinue
            }
            if (!(Test-Path -LiteralPath 'dist')) {
                Move-Item -LiteralPath $distBackup -Destination 'dist' -Force -ErrorAction SilentlyContinue
            }
        } elseif ($hadDist) {
            New-Item -ItemType Directory -Force -Path 'dist' | Out-Null
            Get-ChildItem -LiteralPath $distBackup -Force | Copy-Item -Destination 'dist' -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
    throw
} finally {
    Pop-Location
}
