#Requires -RunAsAdministrator
<#
.SYNOPSIS
The whole-disk overwrite on a real spare disk: what the firmware path says, what each tier plans and how long it
takes, and raw images afterwards for the recovery tools. Everything on the disk is erased.

.DESCRIPTION
For physical disk -Disk, which must report exactly the serial -Serial and -Size bytes and must not be the
system or boot disk:

  1. `prioritywipe firmware <disk>` (read-only) and `prioritywipe sanitize <disk> --dry-run`: what the drive's own
     sanitize path offers; `prioritywipe plan <disk> --tier <first tier> --items` (dry run, the work list);
     a raw image of the disk as it is (disk-0-before.img), or the image named by -Before when one was taken
     earlier and the disk has not been written since;
  2. for each tier of -Tiers: `prioritywipe wipe <disk> --tier <tier>` with the serial as the typed confirmation,
     `prioritywipe scan` afterwards, a sample of 1 MiB every -SampleEveryMiB MiB counted zero or not, and a raw image
     (disk-<n>-<tier>.img) unless -NoImages or the sample read all zeros (the image would be zeros too);
  3. with -Sanitize, `prioritywipe sanitize <disk>` at the end (NVMe only in this version; a SATA disk is refused
     and the refusal is recorded).

The images are for the recovery tools (TestDisk, PhotoRec, a signature count) in a container afterwards. Only
disk -Disk is written, and only by prioritywipe; the images, reports and the log go to -Out, which must not hold the
results of an earlier run. Close every window on the disk's volumes first: the run takes the disk offline.

.EXAMPLE
powershell -ExecutionPolicy Bypass -File scripts\verify-real-wipe.ps1 -Disk 11 -Serial <serial> -Size 250059350016 -Out D:\tmp\prioritywipe-ssd-wipe -Before D:\tmp\prioritywipe-ssd\card-2-full.img

.EXAMPLE
powershell -ExecutionPolicy Bypass -File scripts\verify-real-wipe.ps1 -Disk 12 -Serial <serial> -Size 4000787025920 -Tiers full -NoBeforeImage -NoImages -SampleEveryMiB 1024 -RestEveryMin 120 -RestMin 15 -Out D:\tmp\prioritywipe-disk12-full
#>
param(
    [Parameter(Mandatory)] [int]$Disk,
    # The serial number as `prioritywipe list` and Get-Disk show it; the disk is refused when either differs.
    [Parameter(Mandatory)] [string]$Serial,
    # The disk's exact size in bytes as `prioritywipe list` shows it.
    [Parameter(Mandatory)] [uint64]$Size,
    [string[]]$Tiers = @('quick', 'full'),
    [string]$Out = 'D:\tmp\prioritywipe-wipe',
    # An image of the disk as it is now, taken earlier (for example by scripts\image-disk.ps1); with it the hour
    # of imaging before the first tier is skipped. Must be exactly -Size bytes.
    [string]$Before,
    # The prioritywipe binary; by default the release build of this repository.
    [string]$PriorityWipe,
    # Leave out the raw images after the tiers (the recovery-tool check then has only the sample counts).
    [switch]$NoImages,
    # Leave out the image of the disk as it is (when the files on it are known from a copy, as after
    # scripts\refill-disk.ps1); the images after the tiers are still taken.
    [switch]$NoBeforeImage,
    # Spacing of the 1 MiB samples read after each tier; 256 MiB reads 1 GB of a 250 GB disk.
    [int]$SampleEveryMiB = 256,
    # Also run the drive's own sanitize at the end.
    [switch]$Sanitize,
    # For the full tier: pause after this many minutes of writing (`wipe --rest-every`), for drive-managed
    # SMR disks; 0 for no pauses.
    [int]$RestEveryMin = 0,
    # Length of each pause in minutes (`wipe --rest-for`).
    [int]$RestMin = 15
)

if (-not $PriorityWipe) { $PriorityWipe = Join-Path $PSScriptRoot '..\target\release\prioritywipe.exe' }
$ErrorActionPreference = 'Stop'
# Text piped to prioritywipe (the typed confirmation) without a byte-order mark, which Windows PowerShell 5.1 adds.
$OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$Serial = $Serial.Trim()

Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;
public static class RawDisk {
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern SafeFileHandle CreateFileW(string name, uint access, uint share, IntPtr sa, uint disposition,
        uint flags, IntPtr template);
    const uint GENERIC_READ = 0x80000000, SHARE_RW = 3, OPEN_EXISTING = 3;
    static SafeFileHandle Open(string device) {
        SafeFileHandle h = CreateFileW(device, GENERIC_READ, SHARE_RW, IntPtr.Zero, OPEN_EXISTING, 0, IntPtr.Zero);
        if (h.IsInvalid) throw new IOException("cannot open " + device, Marshal.GetLastWin32Error());
        return h;
    }
    // Copy the first `size` bytes of `device` (read-only) to the file `dest`; returns the bytes copied.
    public static long Copy(string device, string dest, long size) {
        using (SafeFileHandle h = Open(device))
        using (FileStream src = new FileStream(h, FileAccess.Read, 1))
        using (FileStream dst = new FileStream(dest, FileMode.CreateNew, FileAccess.Write, FileShare.None, 1 << 20)) {
            byte[] buf = new byte[4 << 20];
            long done = 0;
            while (done < size) {
                int want = (int)Math.Min((long)buf.Length, size - done);
                int got = src.Read(buf, 0, want);
                if (got <= 0) throw new IOException("short read at byte " + done);
                dst.Write(buf, 0, got);
                done += got;
            }
            return done;
        }
    }
    // Read `len` bytes at every multiple of `every` below `size` (read-only); returns the number of samples that
    // hold a non-zero byte, and the number of samples in `taken`.
    public static long CountNonZeroSamples(string device, long size, long every, int len, out long taken) {
        using (SafeFileHandle h = Open(device))
        using (FileStream src = new FileStream(h, FileAccess.Read, 1)) {
            byte[] buf = new byte[len];
            long nonZero = 0;
            taken = 0;
            for (long at = 0; at + len <= size; at += every) {
                src.Seek(at, SeekOrigin.Begin);
                int got = 0;
                while (got < len) {
                    int n = src.Read(buf, got, len - got);
                    if (n <= 0) throw new IOException("short read at byte " + (at + got));
                    got += n;
                }
                taken++;
                for (int i = 0; i < len; i++) { if (buf[i] != 0) { nonZero++; break; } }
            }
            return nonZero;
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

function Get-Listed {
    $json = & $PriorityWipe --json list
    if ($LASTEXITCODE -ne 0) { throw "prioritywipe list failed (exit $LASTEXITCODE)" }
    # Held in a variable first, so that Windows PowerShell 5.1 unrolls the array.
    $disks = $json | ConvertFrom-Json
    @($disks) | Where-Object { [int]$_.number -eq $Disk } | Select-Object -First 1
}

# Every check that the device is the disk meant, by serial and size, never by number alone; throws before
# anything is written otherwise. Run again before every tier: numbers move when a disk is attached or removed.
function Assert-Disk {
    $listed = Get-Listed
    $d = Get-Disk -Number $Disk -ErrorAction SilentlyContinue
    $problems = @()
    if (-not $listed) { $problems += "prioritywipe does not list disk $Disk" }
    elseif ($listed.is_system) { $problems += "disk $Disk is the system disk" }
    elseif ("$($listed.serial)".Trim() -ne $Serial) { $problems += "prioritywipe lists disk $Disk with serial '$($listed.serial)', not '$Serial'" }
    elseif ([uint64]$listed.size_bytes -ne $Size) { $problems += "prioritywipe lists disk $Disk with $($listed.size_bytes) bytes, not $Size" }
    if (-not $d) { $problems += "Get-Disk does not know disk $Disk" }
    else {
        if ("$($d.SerialNumber)".Trim() -ne $Serial) { $problems += "Windows lists disk $Disk with serial '$($d.SerialNumber)', not '$Serial'" }
        if ([uint64]$d.Size -ne $Size) { $problems += "Windows lists disk $Disk with $($d.Size) bytes, not $Size" }
        if ($d.IsBoot -or $d.IsSystem) { $problems += "disk $Disk is a boot or system disk" }
    }
    if ($problems) { throw "Not the disk meant; nothing was written: $($problems -join '; ')." }
    Write-Host "Disk ${Disk}: $($listed.model), serial '$($listed.serial)', $Size bytes, bus $($listed.bus), volumes: $(if ($listed.volumes) { $listed.volumes -join ' ' } else { 'none' })"
}

function Save-Image([string]$Name) {
    $dest = Join-Path $Out "$Name.img"
    $t = [Diagnostics.Stopwatch]::StartNew()
    $n = [RawDisk]::Copy("\\.\PhysicalDrive$Disk", $dest, [int64]$Size)
    Write-Host ("Image {0}: {1:N0} bytes in {2:N0} s ({3:N1} MB/s)." -f $dest, $n, $t.Elapsed.TotalSeconds, ($n / 1e6 / $t.Elapsed.TotalSeconds))
}

# The share of 1 MiB samples that hold anything but zeros; returns that count.
function Measure-Samples {
    $taken = [int64]0
    $t = [Diagnostics.Stopwatch]::StartNew()
    $nonZero = [RawDisk]::CountNonZeroSamples("\\.\PhysicalDrive$Disk", [int64]$Size, [int64]$SampleEveryMiB * 1MB, 1MB, [ref]$taken)
    Write-Host ("Samples: {0:N0} of {1:N0} MiB pieces (one every {2} MiB) hold non-zero bytes ({3:P1}); read in {4:N0} s." -f $nonZero, $taken, $SampleEveryMiB, ($nonZero / [math]::Max($taken, 1)), $t.Elapsed.TotalSeconds)
    $nonZero
}

New-Item -ItemType Directory -Force -Path $Out | Out-Null
$log = Join-Path $Out 'verify-real-wipe.log'
Start-Transcript -Path $log -Append | Out-Null
Write-Host "Log: $log"
try {
    if (-not (Test-Path $PriorityWipe)) { throw "prioritywipe.exe not found at $PriorityWipe; build it first (scripts\cargo-msvc.ps1 -- build -p sp-cli --release)." }
    if ($Before) {
        $b = Get-Item $Before -ErrorAction SilentlyContinue
        if (-not $b) { throw "-Before $Before does not exist." }
        if ([uint64]$b.Length -ne $Size) { throw "-Before $Before is $($b.Length) bytes, not the $Size of this disk." }
    }
    $free = (Get-PSDrive -Name (Split-Path -Qualifier $Out).TrimEnd(':')).Free
    $images = $Tiers.Count + $(if ($Before -or $NoImages -or $NoBeforeImage) { 0 } else { 1 })
    $need = if ($NoImages) { 0 } else { [uint64]$Size * $images }
    if ($free -lt $need + 10GB) { throw "$Out needs $([math]::Round($need / 1GB)) GB for the images; $([math]::Round($free / 1GB)) GB free." }
    $used = @(Get-ChildItem $Out -File -ErrorAction SilentlyContinue | Where-Object { $_.Name -match '^(wipe-\d+-.*\.json|disk-\d+-.*\.img|plan-.*\.json)$' } | ForEach-Object { $_.Name })
    if ($used) { throw "$Out holds the results of an earlier run ($($used -join ', ')); move them away or choose another -Out. Nothing was written." }

    Write-Host "== 1. The disk as it is"
    Assert-Disk
    Invoke-Native { & $PriorityWipe --report (Join-Path $Out 'firmware.json') firmware $Disk 2>&1 }
    Write-Host "firmware exit code: $LASTEXITCODE"
    Invoke-Native { & $PriorityWipe sanitize $Disk --dry-run 2>&1 }
    Write-Host "sanitize --dry-run exit code: $LASTEXITCODE"
    # The work list of a used disk runs to thousands of lines: whole into a file, the head of it into this log.
    $planText = Join-Path $Out "plan-$($Tiers[0]).txt"
    Invoke-Native { & $PriorityWipe --report (Join-Path $Out "plan-$($Tiers[0]).json") plan $Disk --tier $Tiers[0] --items 2>&1 | Out-File -Encoding utf8 $planText }
    Write-Host "plan exit code: $LASTEXITCODE; the work list is in $planText"
    Get-Content $planText -TotalCount 60 | ForEach-Object { Write-Host $_ }
    if ($Before) { Write-Host "Image of the disk as it is: $Before (taken earlier)." }
    elseif ($NoBeforeImage) { Write-Host "No image of the disk as it is (-NoBeforeImage)." }
    elseif (-not $NoImages) { Save-Image 'disk-0-before' }

    $i = 0
    foreach ($tier in $Tiers) {
        $i++
        Write-Host "== $($i + 1). wipe --tier $tier"
        Assert-Disk
        Write-Host "Typed confirmation: $Serial"
        $report = Join-Path $Out "wipe-$i-$tier.json"
        $t = [Diagnostics.Stopwatch]::StartNew()
        $rest = @()
        if ($tier -eq 'full' -and $RestEveryMin -gt 0) { $rest = @('--rest-every', $RestEveryMin, '--rest-for', $RestMin) }
        Invoke-Native { $Serial | & $PriorityWipe --report $report wipe $Disk --tier $tier @rest 2>&1 }
        $code = $LASTEXITCODE
        Write-Host ("wipe exit code: {0}, {1:N0} s from start to report" -f $code, $t.Elapsed.TotalSeconds)
        if ($code -ne 0) { throw "wipe --tier $tier failed (exit $code); see above." }
        Start-Sleep -Seconds 3
        Write-Host "After --tier ${tier}: Windows sees partition style $((Get-Disk -Number $Disk).PartitionStyle), $(@(Get-Partition -DiskNumber $Disk -ErrorAction SilentlyContinue).Count) partitions."
        Invoke-Native { & $PriorityWipe scan $Disk 2>&1 }
        $nonZero = Measure-Samples
        if ($NoImages) { }
        elseif ($nonZero -eq 0) { Write-Host "No image after --tier ${tier}: every sample read as zeros." }
        else { Save-Image "disk-$i-$tier" }
    }

    if ($Sanitize) {
        Write-Host "== $($i + 2). sanitize (the drive's own path)"
        Assert-Disk
        Invoke-Native { $Serial | & $PriorityWipe --report (Join-Path $Out 'sanitize.json') sanitize $Disk 2>&1 }
        Write-Host "sanitize exit code: $LASTEXITCODE"
    }
    Write-Host "Done. Images, reports and this log are in $Out."
} catch {
    Write-Host "FAILED: $($_.Exception.Message)"
    throw
} finally {
    Stop-Transcript | Out-Null
}
