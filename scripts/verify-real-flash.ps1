#Requires -RunAsAdministrator
<#
.SYNOPSIS
The free-space overwrite on a real flash card or stick: what the capacity probe and the read-first choice of stage 5
do on real flash, how fast, and what recovery tools still find. The files on the card are kept.

.DESCRIPTION
For the card or stick behind drive letter -Letter, which must be disk -Disk of exactly -Size bytes, on USB or a
card bus, removable, not the system disk, with that letter on its only volume:

  1. SHA-256 of every file on the volume (kept-0-before.csv), prioritywipe bench, and a raw image of the whole device
     (card-0-before.img; read-only), then `prioritywipe free-space --dry-run --list-deleted` (names on screen and in
     this log only, never in a report);
  2. for each tier of -Tiers: `prioritywipe free-space <disk> [--partition N] --tier <tier> --check-files` (the typed
     confirmation as `prioritywipe` asks for it: `disk N` for a card reader whose slots share one serial or a stick
     without one), then the hashes again (kept-<n>-<tier>.csv) and a raw image (card-<n>-<tier>.img).

The images are for the recovery tools (The Sleuth Kit, PhotoRec) in a container afterwards. Only the card is
written, and only by prioritywipe's free-space runs, which keep the files; the images and logs go to -Out, which must
not hold the results of an earlier run (card-0-before.img of a device of this size is reused). Close every Explorer
window on the card first: the run locks the volume and refuses when something holds it open.

.EXAMPLE
powershell -ExecutionPolicy Bypass -File scripts\verify-real-flash.ps1 -Disk 9 -Letter K -Size 31914983424

.EXAMPLE
powershell -ExecutionPolicy Bypass -File scripts\verify-real-flash.ps1 -Disk 11 -Letter M -Size 250059350016 -AnyBus -Out D:\tmp\prioritywipe-ssd
#>
param(
    [Parameter(Mandatory)] [int]$Disk,
    [Parameter(Mandatory)] [string]$Letter,
    # The device's exact size in bytes as `prioritywipe list` shows it: a second check that it is the card meant.
    [Parameter(Mandatory)] [uint64]$Size,
    [string[]]$Tiers = @('quick', 'full'),
    # The partition number as `prioritywipe scan` counts it (MBR slots 1-4, logical partitions from 5); 0 lets
    # prioritywipe choose, which it does when the device holds one FAT, exFAT or NTFS volume.
    [int]$Partition = 0,
    [string]$Out = 'D:\tmp\prioritywipe-flash',
    # The prioritywipe binary; by default the release build of this repository.
    [string]$PriorityWipe,
    # Leave out the raw images (the recovery-tool check then has nothing to read).
    [switch]$NoImages,
    # Also accept an attached SATA or NVMe disk that is not the system disk (an SSD given for tests), where the
    # default takes only removable USB devices and cards.
    [switch]$AnyBus
)

# Windows PowerShell 5.1 leaves $PSScriptRoot empty in the defaults of a script with mandatory parameters.
if (-not $PriorityWipe) { $PriorityWipe = Join-Path $PSScriptRoot '..\target\release\prioritywipe.exe' }
$ErrorActionPreference = 'Stop'
# Text piped to prioritywipe (the typed confirmation) without a byte-order mark, which Windows PowerShell 5.1 adds.
$OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$Letter = $Letter.TrimEnd(':', '\').ToUpperInvariant()
$PartitionArgs = if ($Partition -gt 0) { @('--partition', "$Partition") } else { @() }

Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;
public static class RawDisk {
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern SafeFileHandle CreateFileW(string name, uint access, uint share, IntPtr sa, uint disposition,
        uint flags, IntPtr template);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool DeviceIoControl(SafeFileHandle h, uint code, IntPtr inBuf, uint inLen, IntPtr outBuf,
        uint outLen, out uint returned, IntPtr overlapped);
    // Lock the volume `volume` (\\.\L:) as prioritywipe will, and unlock it again: the Win32 error of the lock,
    // 0 when it went through. FSCTL_LOCK_VOLUME answers "access denied" (5) while anything holds the volume.
    public static int TryLock(string volume) {
        const uint GENERIC_RW = 0xC0000000, SHARE_RW = 3, OPEN_EXISTING = 3;
        const uint FSCTL_LOCK_VOLUME = 0x00090018, FSCTL_UNLOCK_VOLUME = 0x0009001C;
        using (SafeFileHandle h = CreateFileW(volume, GENERIC_RW, SHARE_RW, IntPtr.Zero, OPEN_EXISTING, 0,
                   IntPtr.Zero)) {
            if (h.IsInvalid) throw new IOException("cannot open " + volume, Marshal.GetLastWin32Error());
            uint n;
            if (!DeviceIoControl(h, FSCTL_LOCK_VOLUME, IntPtr.Zero, 0, IntPtr.Zero, 0, out n, IntPtr.Zero))
                return Marshal.GetLastWin32Error();
            DeviceIoControl(h, FSCTL_UNLOCK_VOLUME, IntPtr.Zero, 0, IntPtr.Zero, 0, out n, IntPtr.Zero);
            return 0;
        }
    }
    // Copy the first `size` bytes of `device` (read-only) to the file `dest`; returns the bytes copied.
    public static long Copy(string device, string dest, long size) {
        const uint GENERIC_READ = 0x80000000, SHARE_RW = 3, OPEN_EXISTING = 3;
        using (SafeFileHandle h = CreateFileW(device, GENERIC_READ, SHARE_RW, IntPtr.Zero, OPEN_EXISTING, 0,
                   IntPtr.Zero)) {
            if (h.IsInvalid) throw new IOException("cannot open " + device, Marshal.GetLastWin32Error());
            using (FileStream src = new FileStream(h, FileAccess.Read, 1))
            using (FileStream dst = new FileStream(dest, FileMode.CreateNew, FileAccess.Write, FileShare.None,
                       1 << 20)) {
                byte[] buf = new byte[4 << 20];
                long done = 0;
                while (done < size) {
                    int want = (int)Math.Min(buf.Length, size - done);
                    int got = src.Read(buf, 0, want);
                    if (got <= 0) throw new IOException("short read at byte " + done);
                    dst.Write(buf, 0, got);
                    done += got;
                }
                return done;
            }
        }
    }
}
'@

# Runs a native command (with `2>&1` inside the block) so that its output passes through PowerShell and reaches
# the log; prioritywipe writes UTF-8 into a pipe. $LASTEXITCODE stays as the program left it.
function Invoke-Native([scriptblock]$Command) {
    $ErrorActionPreference = 'Continue'
    $codePage = [Console]::OutputEncoding
    [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
    try {
        & $Command | ForEach-Object {
            if ($_ -is [System.Management.Automation.ErrorRecord]) { Write-Host $_.Exception.Message } else { Write-Host "$_" }
        }
    } finally {
        [Console]::OutputEncoding = $codePage
    }
}

function Get-AllListed {
    $json = & $PriorityWipe --json list
    if ($LASTEXITCODE -ne 0) { throw "prioritywipe list failed (exit $LASTEXITCODE)" }
    # Held in a variable first, so that Windows PowerShell 5.1 unrolls the array.
    $disks = $json | ConvertFrom-Json
    @($disks)
}

function Get-Listed {
    Get-AllListed | Where-Object { [int]$_.number -eq $Disk } | Select-Object -First 1
}

# What prioritywipe asks to be typed: the serial when no other disk reports it, else `disk N`.
function Get-Token {
    $all = Get-AllListed
    $me = $all | Where-Object { [int]$_.number -eq $Disk } | Select-Object -First 1
    $shared = @($all | Where-Object { [int]$_.number -ne $Disk -and "$($_.serial)".Trim() -eq "$($me.serial)".Trim() })
    if ("$($me.serial)".Trim() -and -not $shared) { $me.serial } else { "disk $Disk" }
}

# Every check that the device is the card meant; throws before anything is written otherwise.
function Assert-Card {
    $listed = Get-Listed
    $part = @(Get-Partition -DriveLetter $Letter -ErrorAction SilentlyContinue)
    $d = Get-Disk -Number $Disk
    $problems = @()
    if (-not $listed) { $problems += "prioritywipe does not list disk $Disk" }
    elseif ($listed.is_system) { $problems += "disk $Disk is the system disk" }
    elseif (-not $AnyBus -and ($listed.bus -notin 'usb', 'card' -or -not $listed.removable)) {
        $problems += "disk $Disk is not a removable USB device or card (bus $($listed.bus), removable $($listed.removable)); -AnyBus takes an attached disk"
    }
    if ([uint64]$d.Size -ne $Size) { $problems += "disk $Disk holds $($d.Size) bytes, not $Size" }
    if ($d.IsBoot -or $d.IsSystem) { $problems += "disk $Disk is a boot or system disk" }
    if ($part.Count -ne 1 -or $part[0].DiskNumber -ne $Disk) { $problems += "${Letter}: is not on disk $Disk" }
    # Windows puts a Microsoft reserved partition (no filesystem) on a GPT disk it formats; it is not counted.
    $data = @(Get-Partition -DiskNumber $Disk | Where-Object { $_.Type -ne 'Reserved' })
    if ($data.Count -ne 1) { $problems += "disk $Disk has more than one partition besides a Microsoft reserved one" }
    if ($Partition -gt 0 -and $part.Count -eq 1 -and $part[0].PartitionNumber -ne $Partition) {
        $problems += "${Letter}: is partition $($part[0].PartitionNumber), not -Partition $Partition"
    }
    if ($problems) { throw "Not the card meant; nothing was written: $($problems -join '; ')." }
    Write-Host "Disk ${Disk}: $($listed.model), serial '$($listed.serial)', $Size bytes, bus $($listed.bus), ${Letter}: $((Get-Volume -DriveLetter $Letter).FileSystem)"
    # The lock prioritywipe will take, tried and released: an Explorer window, the search indexer or a virus
    # scanner holding the volume shows up here, before the hashing and the image (2026-11-05, a stick).
    $err = [RawDisk]::TryLock("\\.\${Letter}:")
    if ($err -ne 0) { throw "${Letter}: cannot be locked (Win32 error $err); close the programs and Explorer windows that use it and run again. Nothing was written." }
}

# SHA-256 as Get-FileHash gives it, read in 4 MiB pieces: Get-FileHash reads 4 KiB at a time, about 8 MB/s
# through a card reader.
function Get-Sha256([string]$Path) {
    $sha = [Security.Cryptography.SHA256]::Create()
    $stream = [IO.FileStream]::new($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read, 4MB)
    try { [BitConverter]::ToString($sha.ComputeHash($stream)).Replace('-', '') } finally { $stream.Dispose(); $sha.Dispose() }
}

function Save-Hashes([string]$Name) {
    $root = "${Letter}:\"
    $files = @(Get-ChildItem $root -Recurse -File -Force -ErrorAction SilentlyContinue |
        Where-Object { $_.FullName -notlike "${root}System Volume Information*" })
    Write-Host ("Hashing {0} files ({1:N1} GB) on ${Letter}: ..." -f $files.Count, (($files | Measure-Object Length -Sum).Sum / 1GB))
    $rows = $files | ForEach-Object { [pscustomobject]@{ Path = $_.FullName.Substring(3); Length = $_.Length; Sha256 = Get-Sha256 $_.FullName } }
    $rows | Sort-Object Path | Export-Csv -NoTypeInformation -Path (Join-Path $Out "$Name.csv")
    Write-Host "Hashed $(@($rows).Count) files on ${Letter}: ($Name.csv)."
    @($rows)
}

function Compare-Hashes($Before, $After) {
    $changed = @(Compare-Object $Before $After -Property Path, Length, Sha256)
    if ($changed) { Write-Host "KEPT FILES CHANGED: $($changed.Count) differences"; $changed | Format-Table | Out-String | Write-Host }
    else { Write-Host "Kept files: all $(@($Before).Count) unchanged." }
    $changed.Count
}

function Save-Image([string]$Name) {
    if ($NoImages) { return }
    $dest = Join-Path $Out "$Name.img"
    $t = [Diagnostics.Stopwatch]::StartNew()
    $n = [RawDisk]::Copy("\\.\PhysicalDrive$Disk", $dest, [int64]$Size)
    Write-Host ("Image {0}: {1:N0} bytes in {2:N0} s ({3:N1} MB/s)." -f $dest, $n, $t.Elapsed.TotalSeconds, ($n / 1e6 / $t.Elapsed.TotalSeconds))
}

New-Item -ItemType Directory -Force -Path $Out | Out-Null
$log = Join-Path $Out 'verify-real-flash.log'
Start-Transcript -Path $log -Append | Out-Null
Write-Host "Log: $log"
try {
    if (-not (Test-Path $PriorityWipe)) { throw "prioritywipe.exe not found at $PriorityWipe; build it first (scripts\cargo-msvc.ps1 -- build -p sp-cli --release)." }
    $free = (Get-PSDrive -Name (Split-Path -Qualifier $Out).TrimEnd(':')).Free
    $need = if ($NoImages) { 0 } else { [uint64]$Size * (1 + $Tiers.Count) }
    if ($free -lt $need + 10GB) { throw "$Out needs $([math]::Round($need / 1GB)) GB for the images; $([math]::Round($free / 1GB)) GB free." }
    # The reports, hashes and images of a run are named by tier: a second run into the same folder overwrote
    # the first one's Quick report and then stopped at its image (2026-11-05). Refused before anything is written.
    $used = @()
    for ($n = 1; $n -le $Tiers.Count; $n++) {
        foreach ($f in "free-$n-$($Tiers[$n - 1]).json", "kept-$n-$($Tiers[$n - 1]).csv", "card-$n-$($Tiers[$n - 1]).img") {
            if (Test-Path (Join-Path $Out $f)) { $used += $f }
        }
    }
    if ($used) { throw "$Out holds the results of an earlier run ($($used -join ', ')); move them away or choose another -Out. Nothing was written." }

    Write-Host "== 1. The card as it is"
    Assert-Card
    $before = Save-Hashes 'kept-0-before'
    Invoke-Native { & $PriorityWipe --report (Join-Path $Out 'bench.json') bench $Disk 2>&1 }
    # A run that stopped before its first write leaves the card as it was: its image stands, when it is of
    # a device of this size (the folder may hold the image of another card).
    $earlier = Get-Item (Join-Path $Out 'card-0-before.img') -ErrorAction SilentlyContinue
    if ($earlier -and [uint64]$earlier.Length -eq $Size) { Write-Host "Image card-0-before.img: kept from an earlier run." }
    elseif ($earlier) { throw "$($earlier.FullName) is $($earlier.Length) bytes, not the $Size of this device; move it away." }
    else { Save-Image 'card-0-before' }
    Invoke-Native { & $PriorityWipe free-space $Disk @PartitionArgs --dry-run --list-deleted 2>&1 }

    $i = 0
    foreach ($tier in $Tiers) {
        $i++
        Write-Host "== $($i + 1). free-space --tier $tier"
        Assert-Card
        $token = Get-Token
        Write-Host "Typed confirmation: $token"
        $report = Join-Path $Out "free-$i-$tier.json"
        $t = [Diagnostics.Stopwatch]::StartNew()
        Invoke-Native { $token | & $PriorityWipe --report $report free-space $Disk @PartitionArgs --tier $tier --check-files 2>&1 }
        $code = $LASTEXITCODE
        Write-Host ("free-space exit code: {0}, {1:N0} s from start to report" -f $code, $t.Elapsed.TotalSeconds)
        if ($code -ne 0) { throw "free-space --tier $tier failed (exit $code); see above." }
        Start-Sleep -Seconds 3
        $after = Save-Hashes "kept-$i-$tier"
        if ((Compare-Hashes $before $after) -ne 0) { throw "kept files changed after --tier $tier" }
        Save-Image "card-$i-$tier"
    }
    Write-Host "Done. Images, hashes, reports and this log are in $Out."
} catch {
    Write-Host "FAILED: $($_.Exception.Message)"
    throw
} finally {
    Stop-Transcript | Out-Null
}
