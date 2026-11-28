#Requires -RunAsAdministrator
<#
.SYNOPSIS
Measures the sequential write speed of a rested disk at chosen places, to tell the normal slowdown from the outer to
the inner tracks apart from a slowdown caused by hours of writing. Writes zeros at those places; data there is lost.

.DESCRIPTION
For physical disk -Disk, which must report exactly the serial -Serial and -Size bytes, must not be the system or boot
disk and must hold no partitions: for each place of -AtGB, sequential 8 MiB writes of zeros for -Seconds, centred on
that place, and the rate. With -Expected (one MB/s value per place, for example the write speed of each stretch of a
Full run, as `wipe --rest-every` reports it) each row also shows the long run's speed against the rested disk's.
Results go to the screen and <Out>\write-speed-profile.csv. Only disk -Disk is written.

.EXAMPLE
# Disk 12 after the Full pass of 2026-11-15: the middle of each 30-minute stretch and that stretch's speed.
powershell -ExecutionPolicy Bypass -File scripts\write-speed-profile.ps1 -Disk 12 -Serial <serial> -Size 4000787025920 -Out D:\tmp\disk12-profile -AtGB 157,466,773,1074,1368,1656,1936,2207,2468,2719,2954,3175,3382,3576,3754,3917,3998 -Expected 172.4,171.8,169.1,164.8,161.6,158.8,152.7,147.8,142.6,135.7,126.3,119.1,111.1,103.8,94.7,86.1,89.2
#>
param(
    [Parameter(Mandatory)] [int]$Disk,
    [Parameter(Mandatory)] [string]$Serial,
    [Parameter(Mandatory)] [uint64]$Size,
    # Comma-separated lists; `powershell -File` hands a list over as one string, so the script splits it.
    [Parameter(Mandatory)] [string[]]$AtGB,
    [string[]]$Expected = @(),
    [double]$Seconds = 20,
    [string]$Out = 'D:\tmp\write-speed-profile'
)

$ErrorActionPreference = 'Stop'
$Serial = $Serial.Trim()
$inv = [System.Globalization.CultureInfo]::InvariantCulture
$places = @($AtGB -join ',' -split ',' | Where-Object { $_.Trim() } | ForEach-Object { [double]::Parse($_.Trim(), $inv) })
$speeds = @($Expected -join ',' -split ',' | Where-Object { $_.Trim() } | ForEach-Object { [double]::Parse($_.Trim(), $inv) })
if ($speeds.Count -and $speeds.Count -ne $places.Count) { throw "-Expected needs one value per place of -AtGB ($($places.Count))." }

Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;
public static class SpeedProbe {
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
    public const int Chunk = 8 << 20;
    static SafeFileHandle handle;
    static IntPtr zeros;

    // Unbuffered, write-through, like prioritywipe's own writes; the buffer is page-aligned zeros.
    public static void Open(string device) {
        handle = CreateFileW(device, GENERIC_READ | GENERIC_WRITE, SHARE_RW, IntPtr.Zero, OPEN_EXISTING,
            NO_BUFFERING | WRITE_THROUGH, IntPtr.Zero);
        if (handle.IsInvalid) throw new Win32Exception(Marshal.GetLastWin32Error(), "cannot open " + device);
        zeros = VirtualAlloc(IntPtr.Zero, (UIntPtr)Chunk, 0x3000, 4);
        if (zeros == IntPtr.Zero) throw new Win32Exception(Marshal.GetLastWin32Error(), "VirtualAlloc");
    }

    public static void Close() {
        if (handle != null) { FlushFileBuffers(handle); handle.Dispose(); handle = null; }
    }

    // Sequential writes from `start` for `secs` or until `end`; returns bytes per second.
    public static double Rate(long start, long end, double secs) {
        long at;
        uint done;
        if (!SetFilePointerEx(handle, start, out at, 0)) throw new Win32Exception(Marshal.GetLastWin32Error(), "seek");
        var clock = Stopwatch.StartNew();
        long bytes = 0;
        while (clock.Elapsed.TotalSeconds < secs && start + bytes + Chunk <= end) {
            if (!WriteFile(handle, zeros, (uint)Chunk, out done, IntPtr.Zero))
                throw new Win32Exception(Marshal.GetLastWin32Error(), "write at " + (start + bytes));
            if (done != Chunk) throw new IOException("short write at " + (start + bytes));
            bytes += Chunk;
        }
        FlushFileBuffers(handle);
        return bytes / clock.Elapsed.TotalSeconds;
    }
}
'@

New-Item -ItemType Directory -Force -Path $Out | Out-Null
$csv = Join-Path $Out 'write-speed-profile.csv'
if (Test-Path $csv) { throw "$csv exists; choose another -Out so that two runs do not mix." }
$d = Get-Disk -Number $Disk
$problems = @()
if ("$($d.SerialNumber)".Trim() -ne $Serial) { $problems += "serial '$("$($d.SerialNumber)".Trim())', not '$Serial'" }
if ([uint64]$d.Size -ne $Size) { $problems += "$($d.Size) bytes, not $Size" }
if ($d.IsBoot -or $d.IsSystem) { $problems += 'a boot or system disk' }
if (@(Get-Partition -DiskNumber $Disk -ErrorAction SilentlyContinue).Count -gt 0) { $problems += 'it has partitions (wipe it first)' }
if ($problems) { throw "Disk ${Disk}: $($problems -join '; '). Nothing was written." }
Write-Host "Disk ${Disk}: $($d.FriendlyName), serial $Serial, $([math]::Round($Size / 1e12, 2)) TB. Writing zeros for $Seconds s at $($places.Count) places."

# Each window is centred on its place and kept inside the disk, aligned to the 8 MiB chunk.
$span = [long](200e6 * $Seconds)
$rows = @()
[SpeedProbe]::Open("\\.\PhysicalDrive$Disk")
try {
    for ($i = 0; $i -lt $places.Count; $i++) {
        $start = [long]($places[$i] * 1e9) - [long]($span / 2)
        $start = [math]::Max([long]0, [math]::Min($start, [long]$Size - $span))
        $start -= $start % [SpeedProbe]::Chunk
        $rate = [SpeedProbe]::Rate($start, [long]$Size, $Seconds) / 1e6
        $row = [ordered]@{ 'At GB' = $places[$i]; 'Rested MB/s' = [math]::Round($rate, 1) }
        if ($speeds.Count) {
            $row['Long run MB/s'] = $speeds[$i]
            $row['Long run vs rested'] = '{0:+0.0;-0.0}%' -f (($speeds[$i] / $rate - 1) * 100)
        }
        $rows += [pscustomobject]$row
        Write-Host ("  {0:HH:mm:ss}  {1,6} GB  {2,6:N1} MB/s" -f (Get-Date), $places[$i], $rate)
    }
} finally {
    [SpeedProbe]::Close()
}
$rows | Format-Table -AutoSize | Out-String -Width 200 | Write-Host
$rows | Export-Csv -NoTypeInformation -Encoding ascii $csv
Write-Host "Only disk $Disk was written. Results: $csv"
