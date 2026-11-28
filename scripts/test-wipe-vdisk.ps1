#Requires -RunAsAdministrator
<#
.SYNOPSIS
End-to-end run of `prioritywipe wipe` on a throwaway VHDX: creates and attaches it, puts an NTFS volume with a
marker file on it, checks that the disk number really is that virtual disk, overwrites it through the
physical-disk code path, scans it afterwards and detaches and deletes it.

.DESCRIPTION
Only the VHDX file on the host filesystem is ever written. Before the overwrite the script re-reads the disk
list and refuses to go on unless the chosen number is a virtual disk ("Msft Virtual Disk", bus virtual) of the
expected size that carries the test volume; the typed confirmation is the disk's serial number, or "disk N"
when the device reports none, exactly as `prioritywipe wipe` asks for it on a terminal.

Needs an elevated prompt (diskpart, the raw disk). Everything printed goes to the console; wrap the call to
capture it, for example:
  pwsh -NoProfile -ExecutionPolicy Bypass -Command "& 'scripts\test-wipe-vdisk.ps1' *> D:\tmp\wipe-vdisk.log"

.EXAMPLE
scripts\test-wipe-vdisk.ps1
scripts\test-wipe-vdisk.ps1 -Tier quick -Keep
#>
param(
    # Where the VHDX file is created.
    [string]$Path = 'D:\tmp\prioritywipe-wipe-test.vhdx',
    # Maximum size of the expandable VHDX in MB (the benchmark needs at least 192).
    [int]$SizeMB = 256,
    # The prioritywipe binary.
    [string]$PriorityWipe = (Join-Path $PSScriptRoot '..\target\debug\prioritywipe.exe'),
    # Tier to run.
    [string]$Tier = 'full',
    # Where the report of the run is written.
    [string]$Report = 'D:\tmp\prioritywipe-wipe-test.txt',
    # Keep the VHDX attached afterwards instead of detaching and deleting it.
    [switch]$Keep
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

function Get-Disks {
    $json = & $PriorityWipe --json list
    if ($LASTEXITCODE -ne 0) { throw "prioritywipe list failed (exit $LASTEXITCODE)" }
    # Windows PowerShell 5.1 passes the parsed JSON array down the pipeline as one object; held in a variable
    # first, it is unrolled into its disks as any array is.
    $disks = $json | ConvertFrom-Json
    @($disks)
}

function Get-VirtualDiskNumbers {
    @(Get-Disks | Where-Object { $_.bus -eq 'virtual' } | ForEach-Object { [int]$_.number })
}

function Remove-TestDisk {
    Invoke-Diskpart @("select vdisk file=`"$Path`"", 'detach vdisk') | Out-Null
    Remove-Item $Path -Force -ErrorAction SilentlyContinue
    Write-Host "Detached and deleted $Path."
}

if (-not (Test-Path $PriorityWipe)) { throw "prioritywipe.exe not found at $PriorityWipe; build it first (scripts\cargo-msvc.ps1 -- build -p sp-cli)." }
if (Test-Path $Path) { throw "$Path already exists. Remove it first (scripts\test-vdisk.ps1 -Path `"$Path`" -Remove), or pass another -Path." }
if ($SizeMB -lt 192) { throw "-SizeMB must be at least 192 (three 64 MiB benchmark chunks)." }
$dir = Split-Path -Parent $Path
if ($dir -and -not (Test-Path $dir)) { New-Item -ItemType Directory -Path $dir | Out-Null }

Write-Host "== 1. Create and attach the VHDX"
$before = Get-VirtualDiskNumbers
Invoke-Diskpart @(
    "create vdisk file=`"$Path`" maximum=$SizeMB type=expandable",
    "select vdisk file=`"$Path`"",
    'attach vdisk'
) | Out-Null
Start-Sleep -Seconds 2
try {
    $new = @((Get-VirtualDiskNumbers) | Where-Object { $before -notcontains $_ })
} catch {
    Remove-TestDisk
    throw
}
if ($new.Count -ne 1) {
    Remove-TestDisk
    throw "Could not single out the new virtual disk (before: $($before -join ', '); new: $($new -join ', ')); the VHDX was detached again."
}
$n = $new[0]
$fresh = Get-Disks | Where-Object { [int]$_.number -eq $n } | Select-Object -First 1
$freshSizeOk = $fresh -and ([math]::Abs([double]$fresh.size_bytes - $SizeMB * 1MB) -le ($SizeMB * 1MB * 0.05))
if (-not $fresh -or $fresh.model -notlike '*Virtual Disk*' -or $fresh.bus -ne 'virtual' -or -not $freshSizeOk -or $fresh.is_system -or $fresh.volumes.Count -gt 0) {
    Remove-TestDisk
    throw "Disk $n is not an empty virtual disk of $SizeMB MB; the VHDX was detached again and nothing was touched."
}
Write-Host "Attached as physical disk $n ($($fresh.model), $($fresh.size_bytes) bytes, no volumes)."

Write-Host "== 2. Put an NTFS volume with a marker file on it"
Invoke-Diskpart @(
    "select disk $n",
    'clean',
    'convert mbr',
    'create partition primary',
    'format fs=ntfs quick label=WIPETEST',
    'assign'
) | Out-Null
Start-Sleep -Seconds 2
$volume = Get-Volume -FileSystemLabel 'WIPETEST' -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $volume -or -not $volume.DriveLetter) {
    Remove-TestDisk
    throw "The test volume did not get a drive letter; the VHDX was detached again."
}
$letter = "$($volume.DriveLetter):"
Set-Content -Path "$letter\marker.txt" -Value ('PRIORITYWIPE MARKER ' * 1000) -Encoding ascii
Write-Host "Volume $letter (NTFS, label WIPETEST) holds marker.txt."

Write-Host "== 3. Check the disk before the overwrite"
$disk = Get-Disks | Where-Object { [int]$_.number -eq $n } | Select-Object -First 1
$sizeOk = [math]::Abs([double]$disk.size_bytes - $SizeMB * 1MB) -le ($SizeMB * 1MB * 0.05)
$looksRight = $disk -and $disk.bus -eq 'virtual' -and $disk.model -like '*Virtual Disk*' -and $sizeOk -and -not $disk.is_system -and ($disk.volumes -contains $letter)
Write-Host ("Disk {0}: {1}, serial '{2}', {3} bytes, bus {4}, volumes {5}, system {6}" -f $n, $disk.model, $disk.serial, $disk.size_bytes, $disk.bus, ($disk.volumes -join ' '), $disk.is_system)
if (-not $looksRight) {
    Remove-TestDisk
    throw "Disk $n does not look like the test VHDX; nothing was written and the VHDX was detached again."
}
$token = if ($disk.serial) { $disk.serial } else { "disk $n" }

Write-Host "== 4. prioritywipe wipe $n --tier $Tier (confirmation: '$token')"
$token | & $PriorityWipe wipe $n --tier $Tier --report $Report
$code = $LASTEXITCODE
Write-Host "wipe exit code: $code"

Write-Host "== 5. After the overwrite"
Start-Sleep -Seconds 2
& $PriorityWipe scan $n
$gone = -not (Get-Volume -FileSystemLabel 'WIPETEST' -ErrorAction SilentlyContinue)
Write-Host ("Test volume gone: {0}" -f $gone)
if (Test-Path $Report) {
    Write-Host "== Report ($Report)"
    Get-Content $Report
}

if (-not $Keep) {
    Write-Host "== 6. Detach and delete the VHDX"
    Remove-TestDisk
} else {
    Write-Host "VHDX kept and attached as disk $n; remove it with scripts\test-vdisk.ps1 -Path `"$Path`" -Remove"
}
if ($code -ne 0) { throw "wipe ended with exit code $code" }
if (-not $gone) { throw "the test volume is still mounted" }
Write-Host "END-TO-END RUN PASSED"
