#Requires -RunAsAdministrator
<#
.SYNOPSIS
A read-only raw image of one whole disk, for recovery or analysis on the image instead of the disk.

.DESCRIPTION
Prints the disk's SMART reliability counters, opens \\.\PhysicalDrive<Disk> for reading only (the disk must report
the serial -Serial, a check that it is the disk meant), and copies every byte to -Out in 1 MiB reads. A read that
fails is repeated in 64 KiB and then 4 KiB pieces; a 4 KiB piece that still fails is written as zeros and listed in
<Out>.bad.txt with its byte offset. The reads go straight to the device (no buffering: a buffered stream turns
every small read into a 1 MiB one, which on a disk that retries made 2026-11-06's first attempt read one sector
per 12 s). Nothing is written to the disk. Stops with the image kept if -Out exists already. Progress every 5 s.

.EXAMPLE
powershell -ExecutionPolicy Bypass -File scripts\image-disk.ps1 -Disk 11 -Serial <serial> -Out D:\tmp\ssd-250\disk11.img
#>
param(
    [Parameter(Mandatory)] [int]$Disk,
    [Parameter(Mandatory)] [string]$Serial,
    [Parameter(Mandatory)] [string]$Out
)
$ErrorActionPreference = 'Stop'

$d = Get-Disk -Number $Disk
if ($d.SerialNumber.Trim() -ne $Serial.Trim()) { throw "Disk $Disk reports serial '$($d.SerialNumber.Trim())', not '$Serial'; nothing was read." }
if ((Test-Path $Out) -and (Get-Item $Out).Length -eq 0) { Remove-Item $Out }   # a run that read nothing
if (Test-Path $Out) { throw "$Out exists already; move it away or choose another name." }
$size = [int64]$d.Size
New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Out) | Out-Null
$free = (Get-PSDrive -Name (Split-Path -Qualifier $Out).TrimEnd(':')).Free
if ($free -lt $size + 1GB) { throw "$Out needs $([math]::Round($size / 1GB)) GB; $([math]::Round($free / 1GB)) GB free." }
Write-Host "Disk ${Disk}: $($d.FriendlyName), serial $($d.SerialNumber.Trim()), $size bytes, $($d.HealthStatus), $($d.OperationalStatus)"
$smart = Get-PhysicalDisk | Where-Object { $_.SerialNumber.Trim() -eq $Serial.Trim() } | Get-StorageReliabilityCounter -ErrorAction SilentlyContinue
if ($smart) {
    Write-Host ("SMART: {0} h on, wear {1}%, temperature {2} C, read errors total {3} (corrected {4}, uncorrected {5}), write errors {6}, max read latency {7} ms" -f $smart.PowerOnHours, $smart.Wear, $smart.Temperature, $smart.ReadErrorsTotal, $smart.ReadErrorsCorrected, $smart.ReadErrorsUncorrected, $smart.WriteErrorsTotal, $smart.ReadLatencyMax)
} else { Write-Host "SMART: no reliability counters from Windows for this disk." }

Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;
public static class RawRead {
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern SafeFileHandle CreateFileW(string name, uint access, uint share, IntPtr sa, uint disposition,
        uint flags, IntPtr template);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool ReadFile(SafeFileHandle h, byte[] buf, uint n, out uint got, IntPtr overlapped);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool SetFilePointerEx(SafeFileHandle h, long distance, out long position, uint method);
    // Open `device` for reading only; shared, so that a mounted volume does not refuse it.
    public static SafeFileHandle Open(string device) {
        const uint GENERIC_READ = 0x80000000, SHARE_RW = 3, OPEN_EXISTING = 3;
        SafeFileHandle h = CreateFileW(device, GENERIC_READ, SHARE_RW, IntPtr.Zero, OPEN_EXISTING, 0, IntPtr.Zero);
        if (h.IsInvalid) throw new IOException("cannot open " + device, Marshal.GetLastWin32Error());
        return h;
    }
    // Exactly `n` bytes at `offset` into `buf`: 0, or the Win32 error, or -1 for a short read.
    public static int ReadAt(SafeFileHandle h, long offset, byte[] buf, int n) {
        long p;
        if (!SetFilePointerEx(h, offset, out p, 0)) return Marshal.GetLastWin32Error();
        uint got;
        if (!ReadFile(h, buf, (uint)n, out got, IntPtr.Zero)) return Marshal.GetLastWin32Error();
        return got == (uint)n ? 0 : -1;
    }
}
'@

$src = [RawRead]::Open("\\.\PhysicalDrive$Disk")
$dst = [IO.File]::Open($Out, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::Read)
$badList = New-Object Collections.Generic.List[string]
$sizes = @(1MB, 64KB, 4KB)
$buf = New-Object byte[] 1MB
$zero = New-Object byte[] 4KB
$t = [Diagnostics.Stopwatch]::StartNew()
$done = [int64]0
$lastShown = 0.0
$lastDone = [int64]0
$errors = 0

# Read `n` bytes at `at` with pieces of $sizes[$level] and down; writes them to $dst.
function Copy-Piece([int64]$at, [int]$n, [int]$level) {
    $piece = $sizes[$level]
    for ($p = $at; $p -lt $at + $n; $p += $piece) {
        $len = [int][Math]::Min([int64]$piece, [int64]($at + $n - $p))
        $err = [RawRead]::ReadAt($src, $p, $buf, $len)
        if ($err -eq 0) { $dst.Write($buf, 0, $len); continue }
        $script:errors++
        if ($level + 1 -lt $sizes.Count) { Copy-Piece $p $len ($level + 1) }
        else {
            # 4 KiB that will not read: zeros, and its offset in the list.
            $dst.Write($zero, 0, $len)
            $badList.Add("$p error $err")
        }
    }
}

try {
    while ($done -lt $size) {
        $n = [int][Math]::Min([int64]1MB, [int64]($size - $done))
        Copy-Piece $done $n 0
        $done += $n
        if ($t.Elapsed.TotalSeconds - $lastShown -ge 5) {
            $now = $t.Elapsed.TotalSeconds
            $recent = ($done - $lastDone) / 1e6 / ($now - $lastShown)
            $lastShown = $now; $lastDone = $done
            $rate = $done / 1e6 / $now
            Write-Host ("{0:N2} of {1:N1} GB ({2:P1}), {3:N1} MB/s now, {4:N1} MB/s overall, {5:N0} s left at that rate, {6} failed reads, {7} unreadable 4 KiB pieces" -f ($done / 1e9), ($size / 1e9), ($done / $size), $recent, $rate, (($size - $done) / 1e6 / [Math]::Max($rate, 0.01)), $errors, $badList.Count)
        }
    }
} finally {
    $src.Dispose(); $dst.Dispose()
}
if ($badList.Count -gt 0) { [IO.File]::WriteAllLines("$Out.bad.txt", $badList) }
Write-Host ("Image {0}: {1:N0} bytes in {2:N0} s ({3:N1} MB/s), {4} failed reads, {5} unreadable 4 KiB pieces{6}." -f $Out, $done, $t.Elapsed.TotalSeconds, ($done / 1e6 / $t.Elapsed.TotalSeconds), $errors, $badList.Count, $(if ($badList.Count) { " (offsets in $Out.bad.txt)" } else { '' }))
