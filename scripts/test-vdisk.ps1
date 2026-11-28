#Requires -RunAsAdministrator
<#
.SYNOPSIS
Creates a small expandable VHDX and attaches it as a raw virtual disk for PriorityWipe end-to-end runs, or
detaches and deletes it again with -Remove.

.DESCRIPTION
The VHDX is created with diskpart (create vdisk ... type=expandable) and attached without initialization:
no partition table, no volume, nothing mounted. Windows then shows it as a physical disk of bus type
"virtual" (model "Msft Virtual Disk"), which is what `prioritywipe list`, `bench <n>` and `plan <n>` see.
Only the VHDX file on the host filesystem is written; no real disk is touched.

Needs an elevated prompt (diskpart). The disk number is taken from `prioritywipe list --json`: the virtual
disk that was not there before the attach.

.EXAMPLE
scripts\test-vdisk.ps1
scripts\test-vdisk.ps1 -Path D:\tmp\prioritywipe-test.vhdx -SizeMB 2048
scripts\test-vdisk.ps1 -Remove
#>
param(
    # Where the VHDX file is created.
    [string]$Path = 'D:\tmp\prioritywipe-test.vhdx',
    # Maximum size of the expandable VHDX in MB (the benchmark needs at least 192).
    [int]$SizeMB = 1024,
    # The prioritywipe binary used to read the disk list.
    [string]$PriorityWipe = (Join-Path $PSScriptRoot '..\target\debug\prioritywipe.exe'),
    # Detach the VHDX and delete the file.
    [switch]$Remove
)

$ErrorActionPreference = 'Stop'

function Invoke-Diskpart([string[]]$Lines) {
    $script = Join-Path ([IO.Path]::GetTempPath()) ("prioritywipe-diskpart-{0}.txt" -f [IO.Path]::GetRandomFileName())
    Set-Content -Path $script -Value $Lines -Encoding ascii
    try {
        $output = & diskpart /s $script 2>&1
        if ($LASTEXITCODE -ne 0) { throw "diskpart failed (exit $LASTEXITCODE):`n$($output -join "`n")" }
        $output
    } finally {
        Remove-Item $script -Force -ErrorAction SilentlyContinue
    }
}

function Get-VirtualDiskNumbers {
    if (-not (Test-Path $PriorityWipe)) {
        throw "prioritywipe.exe not found at $PriorityWipe. Build it first (scripts\cargo-msvc.ps1 build --workspace) or pass -PriorityWipe."
    }
    $disks = & $PriorityWipe --json list | ConvertFrom-Json
    @($disks | Where-Object { $_.bus -eq 'virtual' } | ForEach-Object { [int]$_.number })
}

if ($Remove) {
    if (-not (Test-Path $Path)) {
        Write-Host "$Path does not exist; nothing to remove."
        return
    }
    Invoke-Diskpart @("select vdisk file=`"$Path`"", 'detach vdisk') | Out-Null
    Remove-Item $Path -Force
    Write-Host "Detached and deleted $Path."
    return
}

if (Test-Path $Path) { throw "$Path already exists. Run with -Remove first, or pass another -Path." }
if ($SizeMB -lt 192) { throw "-SizeMB must be at least 192 (three 64 MiB benchmark chunks)." }
$dir = Split-Path -Parent $Path
if ($dir -and -not (Test-Path $dir)) { New-Item -ItemType Directory -Path $dir | Out-Null }

$before = Get-VirtualDiskNumbers
Invoke-Diskpart @(
    "create vdisk file=`"$Path`" maximum=$SizeMB type=expandable",
    "select vdisk file=`"$Path`"",
    'attach vdisk'
) | Out-Null
Start-Sleep -Seconds 2
$after = Get-VirtualDiskNumbers
$new = @($after | Where-Object { $before -notcontains $_ })

if ($new.Count -eq 1) {
    $n = $new[0]
    Write-Host "VHDX $Path ($SizeMB MB, expandable) is attached as physical disk $n (raw: no partitions, no volumes)."
    Write-Host "Try (elevated):  $PriorityWipe bench $n     $PriorityWipe plan $n --tier quick --dry-run"
    Write-Host "Remove with:     $PSCommandPath -Path `"$Path`" -Remove"
} else {
    Write-Warning "Could not single out the new disk (virtual disks before: $($before -join ', '); after: $($after -join ', ')). It is attached; pick it from the list below."
}
& $PriorityWipe list
