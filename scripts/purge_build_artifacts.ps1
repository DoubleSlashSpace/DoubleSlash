<#
.SYNOPSIS
    List or delete the Cargo output directories that fill this checkout.

.DESCRIPTION
    Dry-run unless -Apply is passed. The allowlist is the Cargo target
    directories named in .gitignore. Each one is recreated by the next build
    that uses it:

      rust/target                                 root workspace, and the desktop
                                                  client (target-dir = ../target)
      rust/target-android                         Android Gradle and ci_local
      rust/target-headless                        build_headless.bat
      rust/doubleslash-android/target             JNI workspace default
      rust/doubleslash-supernode-manager/target   manager workspace default
      rust/doubleslash-client/target              only when target-dir is overridden
      rust/doubleslash-client/target-check        one-off override
      rust/target-check                           one-off override
      rust/target-headless2                       one-off override
      rust/target-headless-check                  one-off override

    The script does not touch dist, .git, profiles, .venv, or the Android
    Gradle trees. It refuses a junction or symlink, and it skips a directory
    whose Cargo lock is held by a running build unless -Force is passed.

    Run from anywhere:

        powershell -ExecutionPolicy Bypass -File scripts/purge_build_artifacts.ps1
        powershell -ExecutionPolicy Bypass -File scripts/purge_build_artifacts.ps1 -Apply
        powershell -ExecutionPolicy Bypass -File scripts/purge_build_artifacts.ps1 -Name target-headless2,target-check -Apply

.PARAMETER Apply
    Delete the selected directories. Without this switch the script only prints
    sizes. -Apply asks you to type purge. Pass -Yes to skip that prompt.

.PARAMETER Yes
    With -Apply, delete without the typed confirmation.

.PARAMETER Force
    Delete a directory even when a Cargo lock file in it is open.

.PARAMETER Name
    Restrict the run to these allowlisted directories. A value may be the path
    relative to the repo (rust/target-headless) or a leaf name (target-headless).
    A leaf name matches every allowlisted directory with that leaf.
#>

[CmdletBinding()]
param(
    [switch]$Apply,
    [switch]$Yes,
    [switch]$Force,
    [string[]]$Name
)

$ErrorActionPreference = 'Stop'

$RepoRoot = [IO.Path]::GetFullPath((Split-Path -Parent $PSScriptRoot))

# Relative paths use backslashes. Keep this list aligned with .gitignore.
$Allowlist = @(
    @{ Path = 'rust\target'; Note = 'root workspace and the desktop client' }
    @{ Path = 'rust\target-android'; Note = 'Android Gradle and ci_local' }
    @{ Path = 'rust\target-headless'; Note = 'build_headless.bat' }
    @{ Path = 'rust\doubleslash-android\target'; Note = 'JNI workspace default' }
    @{ Path = 'rust\doubleslash-supernode-manager\target'; Note = 'manager workspace default' }
    @{ Path = 'rust\doubleslash-client\target'; Note = 'filled only when target-dir is overridden' }
    @{ Path = 'rust\doubleslash-client\target-check'; Note = 'one-off target dir' }
    @{ Path = 'rust\target-check'; Note = 'one-off target dir' }
    @{ Path = 'rust\target-headless2'; Note = 'one-off target dir' }
    @{ Path = 'rust\target-headless-check'; Note = 'one-off target dir' }
)

$LockNames = @('.cargo-lock', '.cargo-build-lock', '.cargo-artifact-lock')

function Format-Gb([int64]$Bytes) {
    '{0,8:N2} GB' -f ($Bytes / 1GB)
}

function Get-TreeStats([string]$Path) {
    $log = Join-Path $env:TEMP ("purge-size-" + [guid]::NewGuid().ToString('n') + '.txt')
    try {
        & robocopy.exe $Path NULL /L /S /NJH /NFL /NDL /NC /NP /BYTES /XJ /R:0 /W:0 /LOG:$log | Out-Null
        $text = ''
        if (Test-Path -LiteralPath $log) {
            $text = [IO.File]::ReadAllText($log)
        }
    } finally {
        if (Test-Path -LiteralPath $log) {
            Remove-Item -LiteralPath $log -Force -ErrorAction SilentlyContinue
        }
    }
    if ($text -notmatch 'Bytes\s*:\s*([0-9,]+)') {
        throw "Could not measure '$Path'."
    }
    $bytes = [int64]($Matches[1] -replace ',', '')
    $files = [int64]0
    if ($text -match 'Files\s*:\s*([0-9,]+)') {
        $files = [int64]($Matches[1] -replace ',', '')
    }
    [pscustomobject]@{ Bytes = $bytes; Files = $files }
}

function Test-FileOpen([string]$Path) {
    try {
        $stream = [IO.File]::Open($Path, 'Open', 'Read', 'None')
        $stream.Dispose()
        return $false
    } catch {
        return $true
    }
}

# Cargo writes its lock beside a profile directory (target/debug, or
# target/<triple>/debug). Look only that far, so a large incremental cache
# is not walked file by file.
function Get-OpenCargoLocks([string]$Path) {
    $open = New-Object System.Collections.Generic.List[string]
    $dirs = New-Object System.Collections.Generic.List[string]
    $dirs.Add($Path)
    $nested = @(Get-ChildItem -LiteralPath $Path -Force -Directory -ErrorAction SilentlyContinue)
    foreach ($dir in $nested) {
        $dirs.Add($dir.FullName)
        foreach ($child in @(Get-ChildItem -LiteralPath $dir.FullName -Force -Directory -ErrorAction SilentlyContinue)) {
            $dirs.Add($child.FullName)
        }
    }
    foreach ($dir in $dirs) {
        foreach ($name in $LockNames) {
            $candidate = Join-Path $dir $name
            if ((Test-Path -LiteralPath $candidate) -and (Test-FileOpen $candidate)) {
                $open.Add($candidate)
            }
        }
    }
    return $open
}

function Assert-DeletableTarget([string]$Relative) {
    $full = [IO.Path]::GetFullPath((Join-Path $RepoRoot $Relative))
    $rootPrefix = $RepoRoot.TrimEnd('\') + '\'
    if (-not $full.StartsWith($rootPrefix, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Refusing '$Relative' because it resolves outside the repo ($full)."
    }
    if (-not (Test-Path -LiteralPath $full)) {
        return $null
    }
    $item = Get-Item -LiteralPath $full -Force
    if (-not $item.PSIsContainer) {
        throw "Refusing '$Relative' because it is a file ($full)."
    }
    if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "Refusing '$Relative' because it is a junction or symlink ($full)."
    }
    return $full
}

function Remove-Tree([string]$Path) {
    $empty = Join-Path $env:TEMP ("purge-empty-" + [guid]::NewGuid().ToString('n'))
    New-Item -ItemType Directory -Path $empty | Out-Null
    $code = 0
    try {
        # Mirror an empty directory over the tree. This is the reliable way to
        # remove a Cargo target on Windows: hundreds of thousands of files,
        # paths past MAX_PATH, and files that Remove-Item gives up on.
        & robocopy.exe $empty $Path /MIR /XJ /R:0 /W:0 /NFL /NDL /NP /NJH /MT:8 | Out-Null
        $code = $LASTEXITCODE
    } finally {
        Remove-Item -LiteralPath $empty -Recurse -Force -ErrorAction SilentlyContinue
    }
    if (Test-Path -LiteralPath $Path) {
        & cmd.exe /c "rmdir /s /q `"$Path`""
    }
    [pscustomobject]@{
        Removed = -not (Test-Path -LiteralPath $Path)
        RobocopyExit = $code
    }
}

function Select-Allowlist {
    if (-not $Name -or $Name.Count -eq 0) {
        return $Allowlist
    }
    $wanted = foreach ($raw in $Name) {
        ($raw -replace '/', '\').Trim().Trim('\')
    }
    $wanted = @($wanted | Where-Object { $_ })
    $selected = New-Object System.Collections.Generic.List[object]
    $matched = @{}
    foreach ($entry in $Allowlist) {
        $leaf = Split-Path -Leaf $entry.Path
        foreach ($token in $wanted) {
            $samePath = [string]::Equals($token, $entry.Path, [StringComparison]::OrdinalIgnoreCase)
            $sameLeaf = [string]::Equals($token, $leaf, [StringComparison]::OrdinalIgnoreCase)
            if ($samePath -or $sameLeaf) {
                $selected.Add($entry)
                $matched[$token] = $true
                break
            }
        }
    }
    $unknown = @($wanted | Where-Object { -not $matched.ContainsKey($_) })
    if ($unknown.Count -gt 0) {
        $known = ($Allowlist | ForEach-Object { $_.Path }) -join "`n    "
        Write-Host ("Unknown target '{0}'." -f ($unknown -join ', ')) -ForegroundColor Red
        Write-Host "Known directories:"
        Write-Host ("    {0}" -f $known)
        exit 1
    }
    return @($selected.ToArray())
}

$selected = @(Select-Allowlist)
$rows = New-Object System.Collections.Generic.List[object]
foreach ($entry in $selected) {
    $full = Assert-DeletableTarget $entry.Path
    if (-not $full) {
        $rows.Add([pscustomobject]@{
            Relative = $entry.Path
            Full = $null
            Note = $entry.Note
            Bytes = [int64]0
            Files = [int64]0
            Missing = $true
            Locks = @()
        })
        continue
    }
    $stats = Get-TreeStats $full
    $locks = @(Get-OpenCargoLocks $full)
    $rows.Add([pscustomobject]@{
        Relative = $entry.Path
        Full = $full
        Note = $entry.Note
        Bytes = $stats.Bytes
        Files = $stats.Files
        Missing = $false
        Locks = $locks
    })
}

Write-Host ""
Write-Host "Cargo output under $RepoRoot" -ForegroundColor Cyan
Write-Host ""
$presentBytes = [int64]0
foreach ($row in $rows) {
    if ($row.Missing) {
        Write-Host ("{0}   {1,8} files   {2}" -f (Format-Gb 0), 'absent', $row.Relative)
        continue
    }
    $presentBytes += $row.Bytes
    Write-Host ("{0}   {1,8} files   {2}" -f (Format-Gb $row.Bytes), $row.Files, $row.Relative)
    Write-Host ("             {0}" -f $row.Note) -ForegroundColor DarkGray
    foreach ($lock in $row.Locks) {
        Write-Host ("             build in progress: {0}" -f $lock) -ForegroundColor Yellow
    }
}
Write-Host ""
$presentCount = @($rows | Where-Object { -not $_.Missing }).Count
$presentNoun = if ($presentCount -eq 1) { 'directory' } else { 'directories' }
Write-Host ("{0} in {1} {2} that are present." -f (Format-Gb $presentBytes).Trim(), $presentCount, $presentNoun)

if (-not $Apply) {
    Write-Host "Dry run. Re-run with -Apply to delete these directories." -ForegroundColor Yellow
    return
}

$toDelete = @($rows | Where-Object { -not $_.Missing })
$skipped = @($rows | Where-Object { -not $_.Missing -and $_.Locks.Count -gt 0 -and -not $Force })
if (-not $Force) {
    $toDelete = @($toDelete | Where-Object { $_.Locks.Count -eq 0 })
}
if ($skipped.Count -gt 0) {
    Write-Host ""
    Write-Host "Skipping directories with a Cargo build in progress. Pass -Force to delete them anyway." -ForegroundColor Yellow
    foreach ($row in $skipped) {
        Write-Host ("    {0}" -f $row.Relative) -ForegroundColor Yellow
    }
}
if ($toDelete.Count -eq 0) {
    Write-Host "Nothing to delete."
    return
}

$deleteBytes = [int64]($toDelete | Measure-Object Bytes -Sum).Sum
if (-not $Yes) {
    if ([Console]::IsInputRedirected) {
        throw "Refusing to delete without a prompt while input is redirected. Pass -Yes with -Apply."
    }
    Write-Host ""
    Write-Host ("This will delete {0} and the next build that needs each directory starts from scratch." -f (Format-Gb $deleteBytes).Trim())
    $answer = Read-Host "Type purge to continue"
    if ($answer -cne 'purge') {
        Write-Host "Cancelled."
        exit 1
    }
}

Write-Host ""
$failed = New-Object System.Collections.Generic.List[string]
$removedBytes = [int64]0
foreach ($row in $toDelete) {
    Write-Host ("Removing {0} ({1})..." -f $row.Relative, (Format-Gb $row.Bytes).Trim())
    $result = Remove-Tree $row.Full
    if ($result.Removed) {
        $removedBytes += $row.Bytes
        Write-Host ("    removed {0}" -f $row.Relative) -ForegroundColor Green
    } else {
        $failed.Add($row.Relative)
        $left = Get-TreeStats $row.Full
        Write-Host ("    still present, {0} left (robocopy exit {1})" -f (Format-Gb $left.Bytes).Trim(), $result.RobocopyExit) -ForegroundColor Red
    }
}
Write-Host ""
Write-Host ("Removed {0}." -f (Format-Gb $removedBytes).Trim()) -ForegroundColor Green
if ($failed.Count -gt 0) {
    throw ("Could not fully remove: {0}" -f ($failed -join ', '))
}
