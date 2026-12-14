@echo off
setlocal EnableExtensions
chcp 65001 >nul 2>&1

rem LyricSync release script. First run bumps 0.x to 1.0.0, each next run adds 0.1 (minor).
rem Commits, tags and pushes; the tag triggers GitHub Actions which publishes the release.
rem Usage: release.bat [commit message] [--no-wait] [--no-pause]

set "LYRICSYNC_BAT=%~f0"
set "LYRICSYNC_ROOT=%~dp0"
set "LYRICSYNC_ARGS=%*"
set "LYRICSYNC_CMDLINE=%cmdcmdline%"

powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -Command "$raw = [System.IO.File]::ReadAllText($env:LYRICSYNC_BAT, [System.Text.Encoding]::UTF8); $marker = '#__' + 'LYRICSYNC_PS_BEGIN__'; $idx = $raw.IndexOf($marker); if ($idx -lt 0) { throw 'Embedded PowerShell payload missing.' }; & ([scriptblock]::Create($raw.Substring($idx + $marker.Length)))"
exit /b %ERRORLEVEL%

#__LYRICSYNC_PS_BEGIN__
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Continue'   # native stderr must not throw in PS 5.1; exit codes are checked manually

try {
    [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
    $OutputEncoding = [System.Text.UTF8Encoding]::new($false)
} catch {}

$argsText = [string]$env:LYRICSYNC_ARGS
$noWait  = $argsText -match '(?i)(^|\s)--no-wait(\s|$)'
$noPause = $argsText -match '(?i)(^|\s)--no-pause(\s|$)'
$userMsg = ($argsText -replace '(?i)(^|\s)--no-wait(?=\s|$)', '' -replace '(?i)(^|\s)--no-pause(?=\s|$)', '').Trim().Trim('"')

$repoRoot = (Resolve-Path -LiteralPath $env:LYRICSYNC_ROOT).Path
Set-Location -LiteralPath $repoRoot

$exitCode = 0
$touched  = $false   # Cargo.toml / Cargo.lock modified but not yet committed
$committed = $false

function Write-Step([string]$m) { Write-Host ""; Write-Host "==> $m" -ForegroundColor Cyan }
function Fail([string]$m) { throw $m }

function Invoke-Git {
    & git @args
    if ($LASTEXITCODE -ne 0) { Fail "git $($args -join ' ') завершился с ошибкой (код $LASTEXITCODE)." }
}
function Get-GitOut {
    $out = & git @args 2>$null
    if ($LASTEXITCODE -ne 0) { return $null }
    return (($out | Out-String).Trim())
}

try {
    # ---- 0. Preflight ------------------------------------------------------
    Write-Step "Проверка окружения..."

    if (-not (Get-Command git.exe -ErrorAction SilentlyContinue)) { Fail "git не найден в PATH." }
    if (-not (Get-Command gh.exe  -ErrorAction SilentlyContinue)) { Fail "GitHub CLI (gh) не найден. Установите: https://cli.github.com" }
    & gh auth status *> $null
    if ($LASTEXITCODE -ne 0) { Fail "gh не авторизован. Выполните: gh auth login" }

    # cargo is only needed to refresh Cargo.lock (CI builds with --locked)
    if (-not (Get-Command cargo.exe -ErrorAction SilentlyContinue)) {
        $cands = @()
        if ($env:CARGO_HOME)   { $cands += (Join-Path $env:CARGO_HOME 'bin') }
        if ($env:USERPROFILE)  { $cands += (Join-Path $env:USERPROFILE '.cargo\bin') }
        $cands += 'D:\AI-Tools\rust\cargo\bin'
        foreach ($d in $cands) {
            if (Test-Path -LiteralPath (Join-Path $d 'cargo.exe')) { $env:PATH = "$d;$env:PATH"; break }
        }
    }
    if (-not (Get-Command cargo.exe -ErrorAction SilentlyContinue)) { Fail "cargo.exe не найден. Установите Rust (https://rustup.rs) или добавьте cargo\bin в PATH." }

    $branch = Get-GitOut rev-parse --abbrev-ref HEAD
    if (-not $branch -or $branch -eq 'HEAD') { Fail "Detached HEAD: переключитесь на ветку (например main)." }
    $remote = Get-GitOut remote get-url origin
    if (-not $remote) { Fail "Не настроен remote 'origin'." }

    Write-Host "Ветка:  $branch"
    Write-Host "Remote: $remote"

    Invoke-Git fetch origin --tags --quiet
    $upstream = Get-GitOut rev-parse --abbrev-ref --symbolic-full-name '@{u}'
    if ($upstream) {
        $behind = [int](Get-GitOut rev-list --count 'HEAD..@{u}')
        if ($behind -gt 0) { Fail "Локальная ветка отстаёт от $upstream на $behind коммит(ов). Сделайте git pull." }
    }

    # ---- 1. Compute new version -------------------------------------------
    Write-Step "Вычисление новой версии..."
    $tomlPath = Join-Path $repoRoot 'Cargo.toml'
    $lockPath = Join-Path $repoRoot 'Cargo.lock'
    $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
    $toml = [System.IO.File]::ReadAllText($tomlPath, [System.Text.Encoding]::UTF8)

    $rx = [regex]'(?ms)(\[workspace\.package\].*?^\s*version\s*=\s*")(\d+)\.(\d+)\.(\d+)(")'
    $m = $rx.Match($toml)
    if (-not $m.Success) { Fail "Не удалось найти version в [workspace.package] файла Cargo.toml." }

    $major = [int]$m.Groups[2].Value
    $minor = [int]$m.Groups[3].Value
    $oldVer = "$major.$minor.$($m.Groups[4].Value)"

    if ($major -lt 1) {
        $newVer = '1.0.0'
        Write-Host "Первый релиз: $oldVer -> $newVer"
    } else {
        $newVer = "$major.$($minor + 1).0"
        Write-Host "Обновление: $oldVer -> $newVer"
    }
    $tag = "v$newVer"

    if (Get-GitOut tag --list $tag) { Fail "Тег $tag уже существует локально." }
    $remoteTag = Get-GitOut ls-remote --tags origin "refs/tags/$tag"
    if ($remoteTag) { Fail "Тег $tag уже существует на GitHub." }

    # ---- 2. Bump version ---------------------------------------------------
    Write-Step "Обновление Cargo.toml и Cargo.lock..."
    $touched = $true
    $newToml = $rx.Replace($toml, { param($mm) $mm.Groups[1].Value + $newVer + $mm.Groups[5].Value }, 1)
    [System.IO.File]::WriteAllText($tomlPath, $newToml, $utf8NoBom)

    & cargo metadata --format-version 1 --offline *> $null    # rewrites workspace versions in Cargo.lock
    if ($LASTEXITCODE -ne 0) {
        & cargo metadata --format-version 1 *> $null           # retry online
        if ($LASTEXITCODE -ne 0) { Fail "cargo metadata не смог обновить Cargo.lock." }
    }
    & cargo metadata --format-version 1 --locked --offline *> $null
    if ($LASTEXITCODE -ne 0) { Fail "Cargo.lock не согласован с Cargo.toml после обновления версии." }

    # ---- 3. Commit, tag, push ---------------------------------------------
    Write-Step "Коммит и тег $tag..."
    Invoke-Git add -A
    $msg = if ($userMsg) { "Release ${tag}: $userMsg" } else { "Release $tag" }
    Invoke-Git commit -m $msg
    $committed = $true
    $touched = $false
    Invoke-Git tag -a $tag -m "LyricSync $tag"

    Write-Step "Отправка на GitHub (ветка $branch + тег $tag)..."
    Invoke-Git push --atomic origin "HEAD:refs/heads/$branch" "refs/tags/$tag"

    Write-Host ""
    Write-Host "Код и тег $tag отправлены. GitHub Actions собирает релиз." -ForegroundColor Green

    # ---- 4. Wait for CI release -------------------------------------------
    if (-not $noWait) {
        Write-Step "Ожидание сборки релиза в GitHub Actions..."
        $runId = $null
        for ($i = 0; $i -lt 30 -and -not $runId; $i++) {
            $json = & gh run list --workflow release.yml --branch $tag --limit 1 --json databaseId 2>$null
            if ($LASTEXITCODE -eq 0 -and $json) {
                $arr = @($json | ConvertFrom-Json)
                if ($arr.Count -gt 0) { $runId = $arr[0].databaseId }
            }
            if (-not $runId) { Start-Sleep -Seconds 2 }
        }
        if (-not $runId) {
            Write-Host "Запуск workflow не найден (проверьте вкладку Actions на GitHub)." -ForegroundColor Yellow
        } else {
            & gh run watch $runId --exit-status --interval 10
            if ($LASTEXITCODE -ne 0) { Fail "Сборка релиза в GitHub Actions провалилась. Смотрите: gh run view $runId --log-failed" }

            $assets = & gh release view $tag --json assets --jq '.assets[].name' 2>$null
            if ($LASTEXITCODE -ne 0 -or -not ($assets -contains 'update.json')) {
                Fail "Релиз $tag опубликован без update.json - автообновление не сработает."
            }
        }
    }

    $relUrl = (($remote -replace '\.git$', '') + "/releases/tag/$tag")
    Write-Host ""
    Write-Host "=====================================================" -ForegroundColor Green
    Write-Host "  ГОТОВО! Версия $newVer выпущена." -ForegroundColor Green
    Write-Host "  $relUrl" -ForegroundColor White
    Write-Host "=====================================================" -ForegroundColor Green
} catch {
    Write-Host ""
    Write-Host "ОШИБКА: $($_.Exception.Message)" -ForegroundColor Red
    if ($touched -and -not $committed) {
        & git checkout -- Cargo.toml Cargo.lock 2>$null
        Write-Host "Изменения версии в Cargo.toml/Cargo.lock откачены." -ForegroundColor Yellow
    } elseif ($committed) {
        Write-Host "Коммит/тег уже созданы локально. Если push не прошёл - повторите: git push --atomic origin HEAD refs/tags/$tag" -ForegroundColor Yellow
    }
    $exitCode = 1
} finally {
    if (-not $noPause -and ($env:LYRICSYNC_CMDLINE -match '(?i)(?:^|\s)/c(?:\s|$)')) {
        Write-Host ""
        & cmd.exe /c pause
    }
}
exit $exitCode
