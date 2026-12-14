@echo off
setlocal EnableExtensions
chcp 65001 >nul 2>&1

set "LYRICSYNC_BAT=%~f0"
set "LYRICSYNC_ROOT=%~dp0"
set "LYRICSYNC_ARGS=%*"
set "LYRICSYNC_CMDLINE=%cmdcmdline%"

powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -Command "$raw = [System.IO.File]::ReadAllText($env:LYRICSYNC_BAT, [System.Text.Encoding]::UTF8); $marker = '#__' + 'LYRICSYNC_PS_BEGIN__'; $idx = $raw.IndexOf($marker); if ($idx -lt 0) { throw 'Embedded PowerShell payload missing.' }; & ([scriptblock]::Create($raw.Substring($idx + $marker.Length)))"
exit /b %ERRORLEVEL%

#__LYRICSYNC_PS_BEGIN__
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

try {
    [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
    $OutputEncoding = [System.Text.UTF8Encoding]::new($false)
} catch {}

# Enable TLS 1.2 (+ TLS 1.3 if supported by this .NET runtime) for GitHub downloads on PowerShell 5.1
$tls = [Net.SecurityProtocolType]::Tls12
try { $tls = $tls -bor [Net.SecurityProtocolType]::Tls13 } catch {}
[Net.ServicePointManager]::SecurityProtocol = $tls

$rawArgs = @()
if (-not [string]::IsNullOrWhiteSpace($env:LYRICSYNC_ARGS)) {
    $rawArgs = @($env:LYRICSYNC_ARGS -split '\s+' | Where-Object { $_ -ne '' })
}
$refreshDeps = ($rawArgs -contains '--refresh') -or ($rawArgs -contains '-Refresh')
$skipBuild   = ($rawArgs -contains '--skip-build') -or ($rawArgs -contains '-SkipBuild')
$noPause     = ($rawArgs -contains '--no-pause') -or ($rawArgs -contains '-NoPause')
$exitCode    = 0

Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

$ortVersion = '1.22.0'
$repoRoot = (Resolve-Path -LiteralPath $env:LYRICSYNC_ROOT).Path
Set-Location -LiteralPath $repoRoot

function Write-Step([string]$msg) {
    Write-Host ""
    Write-Host "==> $msg" -ForegroundColor Cyan
}

function Resolve-CargoEnvironment {
    foreach ($varName in @('CARGO_HOME', 'RUSTUP_HOME')) {
        $current = [Environment]::GetEnvironmentVariable($varName, 'Process')
        if ([string]::IsNullOrWhiteSpace($current)) {
            $fromUser = [Environment]::GetEnvironmentVariable($varName, 'User')
            $fromMachine = [Environment]::GetEnvironmentVariable($varName, 'Machine')
            $resolved = if (-not [string]::IsNullOrWhiteSpace($fromUser)) { $fromUser } else { $fromMachine }
            if (-not [string]::IsNullOrWhiteSpace($resolved)) {
                [Environment]::SetEnvironmentVariable($varName, $resolved, 'Process')
            }
        }
    }

    if (-not (Get-Command cargo.exe -ErrorAction SilentlyContinue)) {
        $candidates = New-Object System.Collections.Generic.List[string]
        if (-not [string]::IsNullOrWhiteSpace($env:CARGO_HOME)) {
            $candidates.Add((Join-Path $env:CARGO_HOME 'bin'))
        }
        if (-not [string]::IsNullOrWhiteSpace($env:USERPROFILE)) {
            $candidates.Add((Join-Path $env:USERPROFILE '.cargo\bin'))
        }
        $candidates.Add('D:\AI-Tools\rust\cargo\bin')

        foreach ($dir in $candidates) {
            if (Test-Path -LiteralPath (Join-Path $dir 'cargo.exe') -PathType Leaf) {
                $env:PATH = "$dir;$env:PATH"
                break
            }
        }
    }

    if (-not (Get-Command cargo.exe -ErrorAction SilentlyContinue)) {
        throw "Не найден cargo.exe. Установите Rust 1.85+ (https://rustup.rs) или добавьте cargo\bin в PATH."
    }
    if (-not (Get-Command rustc.exe -ErrorAction SilentlyContinue)) {
        throw "Не найден rustc.exe. Проверьте установку Rust."
    }
}

function Invoke-DownloadAtomic([string]$Uri, [string]$DestPath, [hashtable]$Headers) {
    $parent = Split-Path -Parent $DestPath
    if (-not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Path $parent -Force | Out-Null
    }
    $part = "$DestPath.part"
    if (Test-Path -LiteralPath $part) {
        Remove-Item -LiteralPath $part -Force -ErrorAction SilentlyContinue
    }
    try {
        Invoke-WebRequest -Uri $Uri -OutFile $part -Headers $Headers -UseBasicParsing
        if (Test-Path -LiteralPath $DestPath) {
            Remove-Item -LiteralPath $DestPath -Force
        }
        Move-Item -LiteralPath $part -Destination $DestPath -Force
    } catch {
        if (Test-Path -LiteralPath $part) {
            Remove-Item -LiteralPath $part -Force -ErrorAction SilentlyContinue
        }
        throw
    }
}

function Get-WebText([string]$Uri, [hashtable]$Headers) {
    $resp = Invoke-WebRequest -Uri $Uri -Headers $Headers -UseBasicParsing
    if ($resp.Content -is [byte[]]) {
        return [System.Text.Encoding]::UTF8.GetString($resp.Content)
    }
    return [string]$resp.Content
}

try {
    Write-Host "=====================================================" -ForegroundColor Green
    Write-Host "  LyricSync — Сборка установочного архива (Win x64)  " -ForegroundColor Green
    Write-Host "=====================================================" -ForegroundColor Green

    # 1. Resolve version from Cargo.toml
    $cargoTomlPath = Join-Path $repoRoot 'Cargo.toml'
    if (-not (Test-Path -LiteralPath $cargoTomlPath -PathType Leaf)) {
        throw "Cargo.toml не найден в $repoRoot"
    }
    $tomlText = Get-Content -LiteralPath $cargoTomlPath -Raw -Encoding UTF8
    if ($tomlText -match '(?m)^\s*version\s*=\s*"([^"]+)"') {
        $ver = "v$($Matches[1])"
    } else {
        $ver = 'v0.1.0'
    }
    Write-Host "Версия релиза: $ver"

    # 2. Build Rust release binaries
    Resolve-CargoEnvironment
    $rustcInfo = (& rustc.exe -vV) -join "`n"
    $isNativeX64Msvc = $rustcInfo -match '(?m)^host:\s*x86_64-pc-windows-msvc\s*$'

    if ($isNativeX64Msvc) {
        $releaseDir = Join-Path $repoRoot 'target\release'
        $cargoArgs = @('build', '--release', '--locked', '-p', 'lyricsync-agent', '-p', 'lyricsync-worker', '-p', 'lyricsync-setup')
    } else {
        $releaseDir = Join-Path $repoRoot 'target\x86_64-pc-windows-msvc\release'
        $cargoArgs = @('build', '--release', '--locked', '--target', 'x86_64-pc-windows-msvc', '-p', 'lyricsync-agent', '-p', 'lyricsync-worker', '-p', 'lyricsync-setup')
    }

    if (-not $skipBuild) {
        Write-Step "Сборка релизных бинарников (lyricsync-agent, lyricsync-worker, lyricsync-setup)..."
        & cargo.exe @cargoArgs
        if ($LASTEXITCODE -ne 0) {
            throw "Сборка cargo build завершилась с ошибкой (код $LASTEXITCODE)."
        }
    } else {
        Write-Step "Пропуск сборки (--skip-build), используем готовые бинарники из $releaseDir"
    }

    foreach ($exeName in @('lyricsync-setup.exe', 'lyricsync-agent.exe', 'lyricsync-worker.exe')) {
        $p = Join-Path $releaseDir $exeName
        if (-not (Test-Path -LiteralPath $p -PathType Leaf)) {
            throw "Не найден собранный файл: $p"
        }
    }

    # 3. Prepare staging & cache directories in %TEMP% (keeps repo clean and avoids filling small project drives)
    $workBase  = Join-Path ([System.IO.Path]::GetTempPath()) 'LyricSync-Packager'
    $dlDir     = Join-Path $workBase 'downloads'
    $stageRoot = Join-Path $workBase "stage-$PID"
    $stage     = Join-Path $stageRoot 'LyricSync'
    $stageBin  = Join-Path $stage 'bin'
    $stageApp  = Join-Path $stage 'spicetify-app'
    $outDir    = Join-Path $repoRoot 'release-out'

    if (Test-Path -LiteralPath $stageRoot) {
        Remove-Item -LiteralPath $stageRoot -Recurse -Force
    }
    New-Item -ItemType Directory -Path $dlDir, $stageBin, $stageApp, $outDir -Force | Out-Null

    $headers = @{ 'User-Agent' = 'LyricSync-Local-Packager' }
    $ghToken = if (-not [string]::IsNullOrWhiteSpace($env:GH_TOKEN)) { $env:GH_TOKEN } elseif (-not [string]::IsNullOrWhiteSpace($env:GITHUB_TOKEN)) { $env:GITHUB_TOKEN } else { $null }
    if ($ghToken) {
        $headers['Authorization'] = "Bearer $ghToken"
    }

    # 4. Copy compiled binaries & Spicetify app
    Write-Step "Копирование бинарников и Spicetify Custom App..."
    Copy-Item -LiteralPath (Join-Path $releaseDir 'lyricsync-setup.exe')  -Destination (Join-Path $stage 'lyricsync-setup.exe') -Force
    Copy-Item -LiteralPath (Join-Path $releaseDir 'lyricsync-agent.exe')  -Destination (Join-Path $stageBin 'lyricsync-agent.exe') -Force
    Copy-Item -LiteralPath (Join-Path $releaseDir 'lyricsync-worker.exe') -Destination (Join-Path $stageBin 'lyricsync-worker.exe') -Force
    Copy-Item -Path (Join-Path $repoRoot 'spicetify-app\*') -Destination $stageApp -Recurse -Force
    Copy-Item -LiteralPath (Join-Path $repoRoot 'README.md') -Destination (Join-Path $stage 'README.md') -Force
    Copy-Item -LiteralPath (Join-Path $repoRoot 'LICENSE')   -Destination (Join-Path $stage 'LICENSE') -Force

    # Write concise Russian 1-click guide for the friend (UTF-8 with BOM for Windows Notepad)
    $installTxt = @"
============================================================
  LyricSync ($ver) — Установка в один клик (Windows x64)
============================================================

КАК УСТАНОВИТЬ:
1. Распакуй ВЕСЬ этот архив в любую папку (НЕ запускай .exe
   напрямую из окна архива!).
2. Дважды кликни на файл:  lyricsync-setup.exe
   (Запускай обычным кликом — НЕ от имени администратора!)
3. Если Windows покажет окно SmartScreen («Система Windows
   защитила ваш компьютер»): нажми «Подробнее» -> «Выполнить в любом случае».
4. В окне установщика нажми «Да» и подожди ~10–15 секунд,
   пока не появится сообщение «LyricSync Installed».
5. Открой Spotify и перейди на экран текста любой песни.

ЧТО ДЕЛАЕТ УСТАНОВЩИК АВТОМАТИЧЕСКИ:
- Проверяет классический десктопный Spotify (версия из Microsoft Store
  не поддерживается Spicetify — если стоит она, установщик подскажет,
  как перейти на обычную версию).
- Если Spicetify ещё не установлен — тихо ставит Spicetify v2.x в лёгком
  режиме (без тормозов интерфейса). Если уже установлен — сохраняет все
  твои темы и расширения.
- Устанавливает LyricSync в %LOCALAPPDATA%\LyricSync\ (без прав админа),
  добавляет в автозапуск и запускает иконку в трее.
- При первой синхронизации трека агент один раз сам скачает нейросеть
  выравнивания (~241 МБ).

КАК УДАЛИТЬ ПОЛНОСТЬЮ (0 байт остатка):
- «Параметры Windows» -> «Приложения» -> «Установленные приложения» ->
  LyricSync -> «Удалить» (либо повторно запусти lyricsync-setup.exe).
"@
    [System.IO.File]::WriteAllText((Join-Path $stage 'INSTALL.txt'), $installTxt, [System.Text.UTF8Encoding]::new($true))

    # 5. Fetch ONNX Runtime CPU DLL (extract ONLY onnxruntime.dll, skip unused PDB/LIB/headers)
    Write-Step "Подготовка ONNX Runtime CPU ($ortVersion)..."
    $ortZip = Join-Path $dlDir "onnxruntime-win-x64-$ortVersion.zip"
    if ($refreshDeps -or -not (Test-Path -LiteralPath $ortZip -PathType Leaf)) {
        $ortUrl = "https://github.com/microsoft/onnxruntime/releases/download/v$ortVersion/onnxruntime-win-x64-$ortVersion.zip"
        Write-Host "  Скачивание $ortUrl ..."
        Invoke-DownloadAtomic -Uri $ortUrl -DestPath $ortZip -Headers $headers
    } else {
        Write-Host "  Используется кэш: $ortZip"
    }
    $ortArchive = [System.IO.Compression.ZipFile]::OpenRead($ortZip)
    try {
        $ortDllEntry = $ortArchive.Entries | Where-Object { $_.Name -ieq 'onnxruntime.dll' } | Select-Object -First 1
        if (-not $ortDllEntry) {
            throw "onnxruntime.dll не найден внутри $ortZip"
        }
        [System.IO.Compression.ZipFileExtensions]::ExtractToFile($ortDllEntry, (Join-Path $stageBin 'onnxruntime.dll'), $true)
    } finally {
        $ortArchive.Dispose()
    }

    # 6. Fetch unpacked --onedir yt-dlp (yt-dlp_win.zip) with SHA-256 verification
    Write-Step "Подготовка yt-dlp (--onedir)..."
    $ytZip = Join-Path $dlDir 'yt-dlp_win.zip'
    if ($refreshDeps -or -not (Test-Path -LiteralPath $ytZip -PathType Leaf)) {
        Write-Host "  Запрос последнего релиза yt-dlp..."
        $ytRel = Invoke-RestMethod -Uri 'https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest' -Headers $headers
        $ytZipAsset = $ytRel.assets | Where-Object { $_.name -ieq 'yt-dlp_win.zip' } | Select-Object -First 1
        if (-not $ytZipAsset) {
            throw "Файл yt-dlp_win.zip отсутствует в релизе $($ytRel.tag_name)"
        }
        $ytPart = "$ytZip.part"
        if (Test-Path -LiteralPath $ytPart) { Remove-Item -LiteralPath $ytPart -Force }
        Write-Host "  Скачивание yt-dlp $($ytRel.tag_name) ($($ytZipAsset.name))..."
        Invoke-WebRequest -Uri $ytZipAsset.browser_download_url -OutFile $ytPart -Headers $headers -UseBasicParsing

        $ytSumsAsset = $ytRel.assets | Where-Object { $_.name -ieq 'SHA2-256SUMS' } | Select-Object -First 1
        if ($ytSumsAsset) {
            $sumsText = Get-WebText -Uri $ytSumsAsset.browser_download_url -Headers $headers
            $expectedLine = ($sumsText -split "`r?`n") | Where-Object { $_ -match '(?i)\s+\*?yt-dlp_win\.zip\s*$' } | Select-Object -First 1
            if ($expectedLine) {
                $expectedHash = ($expectedLine.Trim() -split '\s+')[0].ToLowerInvariant()
                $actualHash = (Get-FileHash -LiteralPath $ytPart -Algorithm SHA256).Hash.ToLowerInvariant()
                if ($actualHash -ne $expectedHash) {
                    Remove-Item -LiteralPath $ytPart -Force -ErrorAction SilentlyContinue
                    throw "Несовпадение SHA-256 для yt-dlp_win.zip: ожидалось $expectedHash, получено $actualHash"
                }
                Write-Host "  SHA-256 yt-dlp_win.zip подтверждён: $actualHash"
            }
        }
        if (Test-Path -LiteralPath $ytZip) { Remove-Item -LiteralPath $ytZip -Force }
        Move-Item -LiteralPath $ytPart -Destination $ytZip -Force
    } else {
        Write-Host "  Используется кэш: $ytZip (передайте --refresh для обновления)"
    }
    $stageYt = Join-Path $stageBin 'yt-dlp'
    New-Item -ItemType Directory -Path $stageYt -Force | Out-Null
    $ytArchive = [System.IO.Compression.ZipFile]::OpenRead($ytZip)
    try {
        $ytExeEntry = $ytArchive.Entries | Where-Object { $_.Name -ieq 'yt-dlp.exe' } | Select-Object -First 1
        if (-not $ytExeEntry) {
            throw "yt-dlp.exe не найден внутри $ytZip"
        }
        $normExe = $ytExeEntry.FullName.Replace('\', '/')
        $prefix = ''
        $slashIdx = $normExe.LastIndexOf('/')
        if ($slashIdx -ge 0) {
            $prefix = $normExe.Substring(0, $slashIdx + 1)
        }
        foreach ($entry in $ytArchive.Entries) {
            $norm = $entry.FullName.Replace('\', '/')
            if ($prefix -ne '' -and -not $norm.StartsWith($prefix, [System.StringComparison]::OrdinalIgnoreCase)) {
                continue
            }
            $rel = if ($prefix -ne '') { $norm.Substring($prefix.Length) } else { $norm }
            if ([string]::IsNullOrWhiteSpace($rel)) { continue }
            if ($rel.StartsWith('/') -or $rel.Contains('..')) {
                throw "Небезопасный путь внутри yt-dlp_win.zip: $rel"
            }
            $targetPath = Join-Path $stageYt ($rel -replace '/', '\')
            if ($rel.EndsWith('/')) {
                New-Item -ItemType Directory -Path $targetPath -Force | Out-Null
            } else {
                $targetParent = Split-Path -Parent $targetPath
                if (-not (Test-Path -LiteralPath $targetParent)) {
                    New-Item -ItemType Directory -Path $targetParent -Force | Out-Null
                }
                [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $targetPath, $true)
            }
        }
    } finally {
        $ytArchive.Dispose()
    }

    # 7. Fetch QuickJS-NG (qjs.exe)
    Write-Step "Подготовка QuickJS-NG (qjs.exe)..."
    $qjsCache = Join-Path $dlDir 'qjs.exe'
    if ($refreshDeps -or -not (Test-Path -LiteralPath $qjsCache -PathType Leaf)) {
        Write-Host "  Запрос последнего релиза quickjs-ng..."
        $qjsRel = Invoke-RestMethod -Uri 'https://api.github.com/repos/quickjs-ng/quickjs/releases/latest' -Headers $headers
        $qjsAsset = $qjsRel.assets | Where-Object { $_.name -ieq 'qjs-windows-x86_64.exe' } | Select-Object -First 1
        if (-not $qjsAsset) {
            $qjsAsset = $qjsRel.assets | Where-Object { $_.name -imatch '^qjs[-_].*win.*(x86_64|x64|amd64).*\.exe$' } | Select-Object -First 1
        }
        if (-not $qjsAsset) {
            throw "Бинарник QuickJS-NG для Windows x64 не найден в релизе $($qjsRel.tag_name)"
        }
        Write-Host "  Скачивание $($qjsAsset.name) ($($qjsRel.tag_name))..."
        Invoke-DownloadAtomic -Uri $qjsAsset.browser_download_url -DestPath $qjsCache -Headers $headers
    } else {
        Write-Host "  Используется кэш: $qjsCache (передайте --refresh для обновления)"
    }
    Copy-Item -LiteralPath $qjsCache -Destination (Join-Path $stageBin 'qjs.exe') -Force

    # 8. Verify staged release layout and asInvoker manifest
    Write-Step "Проверка состава архива и манифеста asInvoker..."
    $required = @(
        'lyricsync-setup.exe',
        'bin\lyricsync-agent.exe',
        'bin\lyricsync-worker.exe',
        'bin\onnxruntime.dll',
        'bin\qjs.exe',
        'bin\yt-dlp\yt-dlp.exe',
        'spicetify-app\manifest.json',
        'spicetify-app\index.js',
        'spicetify-app\sidebar-card.js',
        'spicetify-app\style.css',
        'spicetify-app\token.js',
        'README.md',
        'LICENSE',
        'INSTALL.txt'
    )
    foreach ($rel in $required) {
        $full = Join-Path $stage $rel
        if (-not (Test-Path -LiteralPath $full -PathType Leaf)) {
            throw "Отсутствует обязательный файл релиза: $rel"
        }
    }

    $setupBytes = [System.IO.File]::ReadAllBytes((Join-Path $stage 'lyricsync-setup.exe'))
    $setupAscii = [System.Text.Encoding]::ASCII.GetString($setupBytes)
    if (-not ($setupAscii -match 'requestedExecutionLevel\s+level="asInvoker"')) {
        throw "В lyricsync-setup.exe отсутствует встроенный манифест asInvoker (Windows запросит UAC!)."
    }
    Write-Host "  Все 14 обязательных файлов и манифест asInvoker (без UAC) проверены."

    # 9. Create RFC-compliant ZIP archive (forward slashes) & SHA256SUMS.txt
    Write-Step "Упаковка финального ZIP-архива..."
    $zipName = "LyricSync-$ver-windows-x64.zip"
    $zipPath = Join-Path $outDir $zipName
    if (Test-Path -LiteralPath $zipPath) {
        Remove-Item -LiteralPath $zipPath -Force
    }
    $outZip = [System.IO.Compression.ZipFile]::Open($zipPath, [System.IO.Compression.ZipArchiveMode]::Create)
    try {
        $rootPrefix = $stageRoot.TrimEnd('\', '/') + '\'
        $allFiles = Get-ChildItem -LiteralPath $stage -Recurse -File
        foreach ($f in $allFiles) {
            $relEntry = $f.FullName.Substring($rootPrefix.Length).Replace('\', '/')
            [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                $outZip,
                $f.FullName,
                $relEntry,
                [System.IO.Compression.CompressionLevel]::Optimal
            ) | Out-Null
        }
    } finally {
        $outZip.Dispose()
    }

    $zipHash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $sumsPath = Join-Path $outDir 'SHA256SUMS.txt'
    [System.IO.File]::WriteAllText($sumsPath, "$zipHash  $zipName`r`n", [System.Text.Encoding]::ASCII)

    $sizeMb = [Math]::Round(((Get-Item -LiteralPath $zipPath).Length / 1MB), 2)

    Write-Host ""
    Write-Host "=====================================================" -ForegroundColor Green
    Write-Host "  ГОТОВО! Архив для друга успешно собран:" -ForegroundColor Green
    Write-Host "  Файл:   $zipPath" -ForegroundColor White
    Write-Host "  Размер: $sizeMb МБ" -ForegroundColor White
    Write-Host "  SHA256: $zipHash" -ForegroundColor DarkGray
    Write-Host "=====================================================" -ForegroundColor Green
    Write-Host "Скинь другу только этот ZIP-файл."
    Write-Host "У друга: распаковать архив -> двойной клик по lyricsync-setup.exe -> Да."
    $exitCode = 0
} catch {
    Write-Host ""
    Write-Host "ОШИБКА СБОРКИ: $($_.Exception.Message)" -ForegroundColor Red
    $exitCode = 1
} finally {
    if ((Get-Variable -Name 'stageRoot' -ErrorAction SilentlyContinue) -and (Test-Path -LiteralPath $stageRoot)) {
        Remove-Item -LiteralPath $stageRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
    if (-not $noPause -and ($env:LYRICSYNC_CMDLINE -match '(?i)(?:^|\s)/c(?:\s|$)')) {
        Write-Host ""
        & cmd.exe /c pause
    }
}
exit $exitCode
