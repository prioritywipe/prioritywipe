#Requires -RunAsAdministrator
<#
.SYNOPSIS
Measures how long a drive-managed SMR disk needs to rest: how its write speed holds up under long writing, and how
much of its media cache an idle pause of each length frees. Writes zeros over the disk; everything on it is lost.

.DESCRIPTION
For physical disk -Disk, which must report exactly the serial -Serial and -Size bytes, must not be the system or
boot disk and must hold no partitions (wipe it first):

  1. sequential: zeros in 8 MiB writes from 100 GB onwards for up to -SequentialMinutes, as the Full tier writes;
     shows whether a long sequential pass slows down at all;
  2. fill: 1 MiB writes at random places for up to -FillMinutes, the pattern that goes through the media cache,
     until the write speed collapses (the cliff): the cache is full;
  3. for each pause of -Pauses (minutes): the disk left idle that long, then the random writes again until the
     cliff. The bytes written before the cliff are what the pause freed of the cache; the shortest pause after
     which that stops growing is the pause to use.

The write speed is logged every 10 s (screen, <Out>\smr-pause.csv, <Out>\smr-pause.log). A stretch ends at the
cliff: once 60 s have passed, a rate below -CliffFraction of the stretch's best 10 s for 30 s in a row. Only disk
-Disk is written. Ctrl+C stops the test; the disk keeps whatever was written.

.EXAMPLE
powershell -ExecutionPolicy Bypass -File scripts\smr-pause-test.ps1 -Disk 12 -Serial <serial> -Size 4000787025920 -Out D:\tmp\smr-pause-disk12
#>
param(
    [Parameter(Mandatory)] [int]$Disk,
    [Parameter(Mandatory)] [string]$Serial,
    [Parameter(Mandatory)] [uint64]$Size,
    [string]$Out = 'D:\tmp\smr-pause',
    [double]$SequentialMinutes = 30,
    [double]$FillMinutes = 20,
    # Idle pauses to measure, in minutes, in this order; each follows a stretch that ended at the cliff.
    [double[]]$Pauses = @(2, 5, 10, 20),
    # Longest random-write stretch after a pause, in minutes.
    [double]$StretchMinutes = 15,
    [double]$CliffFraction = 0.4
)

$ErrorActionPreference = 'Stop'
$Serial = $Serial.Trim()

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;
public static class SmrProbe {
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern SafeFileHandle CreateFileW(string name, uint access, uint share, IntPtr sa, uint disposition,
        uint flags, IntPtr template);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool WriteFile(SafeFileHandle h, IntPtr buf, uint len, out uint written, IntPtr overlapped);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool SetFilePointerEx(SafeFileHandle h, long distance, out long position, uint method);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool FlushFileBuffers(SafeFileHandle h);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern IntPtr VirtualAlloc(IntPtr address, UIntPtr size, uint type, uint protect);
    const uint GENERIC_READ = 0x80000000, GENERIC_WRITE = 0x40000000, SHARE_RW = 3, OPEN_EXISTING = 3;
    const uint NO_BUFFERING = 0x20000000, WRITE_THROUGH = 0x80000000;
    const int MaxChunk = 8 << 20;
    static SafeFileHandle handle;
    static IntPtr zeros;

    // Unbuffered, write-through, like prioritywipe's own writes; the buffer is page-aligned zeros.
    public static void Open(string device) {
        handle = CreateFileW(device, GENERIC_READ | GENERIC_WRITE, SHARE_RW, IntPtr.Zero, OPEN_EXISTING,
            NO_BUFFERING | WRITE_THROUGH, IntPtr.Zero);
        if (handle.IsInvalid) throw new Win32Exception(Marshal.GetLastWin32Error(), "cannot open " + device);
        zeros = VirtualAlloc(IntPtr.Zero, (UIntPtr)MaxChunk, 0x3000, 4);
        if (zeros == IntPtr.Zero) throw new Win32Exception(Marshal.GetLastWin32Error(), "VirtualAlloc");
    }

    public static void Close() {
        if (handle != null) { FlushFileBuffers(handle); handle.Dispose(); handle = null; }
    }

    static void Put(long offset, int len) {
        long at;
        uint done;
        if (!SetFilePointerEx(handle, offset, out at, 0) || !WriteFile(handle, zeros, (uint)len, out done, IntPtr.Zero))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "write of " + len + " bytes at " + offset);
        if (done != len) throw new IOException("short write at " + offset);
    }

    // One stretch of writing for up to maxSecs: sequential 8 MiB writes from `position` (moved on), or 1 MiB
    // writes at random 1 MiB places in [lo, hi). The rate of every 10 s goes to `lines` (and the screen). Ends
    // early at the cliff; `cliffSecs` is then when the slow streak began and the return value the bytes written
    // until then (-1 seconds without a cliff, and all bytes written).
    public static long Stretch(string label, bool random, ref long position, long lo, long hi, double maxSecs,
            double cliffFraction, ref ulong seed, List<string> lines, out double cliffSecs, out double totalBytes) {
        const double window = 10, settle = 60, streakNeeded = 30;
        int chunk = random ? (1 << 20) : MaxChunk;
        long slots = (hi - lo) / (1 << 20);
        var clock = Stopwatch.StartNew();
        long bytes = 0, windowBytes = 0, bytesAtStreak = 0;
        double windowStart = 0, best = 0, streakStart = -1;
        cliffSecs = -1;
        while (clock.Elapsed.TotalSeconds < maxSecs) {
            long offset;
            if (random) {
                seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17;
                offset = lo + (long)(seed % (ulong)slots) * (1 << 20);
            } else {
                offset = position;
                position += chunk;
            }
            Put(offset, chunk);
            bytes += chunk; windowBytes += chunk;
            double now = clock.Elapsed.TotalSeconds;
            if (now - windowStart < window) continue;
            double rate = windowBytes / (now - windowStart);
            string line = String.Format(System.Globalization.CultureInfo.InvariantCulture,
                "{0},{1:F0},{2},{3:F1}", label, now, bytes, rate / 1e6);
            lines.Add(line);
            Console.WriteLine("  {0:HH:mm:ss}  {1,-16} {2,6:F0} s  {3,8:N1} GB  {4,7:N1} MB/s", DateTime.Now, label,
                now, bytes / 1e9, rate / 1e6);
            windowStart = now; windowBytes = 0;
            if (now <= settle) { best = Math.Max(best, rate); continue; }
            best = Math.Max(best, rate);
            if (rate < cliffFraction * best) {
                if (streakStart < 0) { streakStart = now - window; bytesAtStreak = bytes - (long)(rate * window); }
                if (now - streakStart >= streakNeeded) { cliffSecs = streakStart; break; }
            } else {
                streakStart = -1;
            }
        }
        FlushFileBuffers(handle);
        totalBytes = bytes;
        return cliffSecs >= 0 ? bytesAtStreak : bytes;
    }
}
'@

New-Item -ItemType Directory -Force -Path $Out | Out-Null
$csv = Join-Path $Out 'smr-pause.csv'
if (Test-Path $csv) { throw "$csv exists; choose another -Out so that two runs do not mix." }
Start-Transcript -Path (Join-Path $Out 'smr-pause.log') -Append | Out-Null
try {
    $d = Get-Disk -Number $Disk
    $problems = @()
    if ("$($d.SerialNumber)".Trim() -ne $Serial) { $problems += "serial '$("$($d.SerialNumber)".Trim())', not '$Serial'" }
    if ([uint64]$d.Size -ne $Size) { $problems += "$($d.Size) bytes, not $Size" }
    if ($d.IsBoot -or $d.IsSystem) { $problems += 'a boot or system disk' }
    if (@(Get-Partition -DiskNumber $Disk -ErrorAction SilentlyContinue).Count -gt 0) { $problems += 'it has partitions (wipe it first)' }
    if ($problems) { throw "Disk ${Disk}: $($problems -join '; '). Nothing was written." }
    Write-Host "Disk ${Disk}: $($d.FriendlyName), serial $Serial, $([math]::Round($Size / 1e12, 2)) TB, $($d.BusType). Writing zeros."

    'stretch,secs,bytes,mb_per_s' | Set-Content -Encoding ascii $csv
    $lines = New-Object 'System.Collections.Generic.List[string]'
    $summary = @()
    [long]$position = 100GB
    [uint64]$seed = 88172645463325252
    $lo = [long]200GB; $hi = [long]($Size - 1GB)
    [SmrProbe]::Open("\\.\PhysicalDrive$Disk")
    function Run-Stretch([string]$Label, [bool]$Random, [double]$Minutes) {
        $cliff = 0.0; $total = 0.0
        Write-Host "== $(Get-Date -Format HH:mm:ss)  $Label ($(if ($Random) { 'random 1 MiB writes' } else { 'sequential 8 MiB writes' }), up to $Minutes min)"
        $before = [SmrProbe]::Stretch($Label, $Random, [ref]$script:position, $lo, $hi, $Minutes * 60, $CliffFraction,
            [ref]$script:seed, $lines, [ref]$cliff, [ref]$total)
        $lines | Add-Content -Encoding ascii $csv
        $rates = @($lines | ForEach-Object { [double]($_ -split ',')[3] })
        $lines.Clear()
        $row = [pscustomobject]@{
            Stretch = $Label
            'GB before cliff' = [math]::Round($before / 1e9, 1)
            'Cliff after s' = if ($cliff -ge 0) { [math]::Round($cliff) } else { 'none' }
            'MB/s first min' = if ($rates.Count) { [math]::Round(($rates | Select-Object -First 6 | Measure-Object -Average).Average, 1) } else { 0 }
            'MB/s last min' = if ($rates.Count) { [math]::Round(($rates | Select-Object -Last 6 | Measure-Object -Average).Average, 1) } else { 0 }
            'GB written' = [math]::Round($total / 1e9, 1)
        }
        Write-Host ("   {0}: {1} GB before the cliff ({2}), {3} -> {4} MB/s" -f $Label, $row.'GB before cliff',
            $(if ($cliff -ge 0) { "cliff after $([math]::Round($cliff)) s" } else { 'no cliff' }), $row.'MB/s first min', $row.'MB/s last min')
        $script:summary += $row
    }
    try {
        Run-Stretch 'sequential' $false $SequentialMinutes
        Run-Stretch 'fill' $true $FillMinutes
        foreach ($p in $Pauses) {
            Write-Host "== $(Get-Date -Format HH:mm:ss)  idle for $p min"
            Start-Sleep -Seconds ([int]($p * 60))
            Run-Stretch "after $p min" $true $StretchMinutes
        }
    } finally {
        [SmrProbe]::Close()
    }
    Write-Host "== $(Get-Date -Format HH:mm:ss)  Summary"
    $summary | Format-Table -AutoSize | Out-String -Width 200 | Write-Host
    $summary | Export-Csv -NoTypeInformation -Encoding ascii (Join-Path $Out 'smr-pause-summary.csv')
    Write-Host "Only disk $Disk was written. Rates every 10 s: $csv"
} finally {
    Stop-Transcript | Out-Null
}
