#Requires -RunAsAdministrator
<#
.SYNOPSIS
Puts a copied set of files back onto a spare test disk, so that a whole-disk tier can be measured on it again:
one GPT partition over the whole disk, NTFS with 4 KiB clusters, the files copied back with robocopy, the copy
checked against the source. Everything on the disk is replaced.

.DESCRIPTION
For physical disk -Disk, which must report exactly the serial -Serial and -Size bytes and must not be the system
or boot disk:

  1. the disk is checked by serial and size (never by number alone) and must be RAW, as `prioritywipe wipe` leaves
     it; a disk with a partition table is refused unless -Replace is given;
  2. Initialize-Disk GPT, one partition over the whole disk with a free drive letter, Format-Volume NTFS with
     4 KiB clusters and the label -Label (a quick format: the free space keeps whatever it holds);
  3. robocopy -Source to the new volume (/E /COPY:DAT /DCOPY:DAT, junctions skipped), log in -Out;
  4. the file count and bytes of the copy are compared with the source, and -Check files chosen evenly through
     the sorted file list are compared by SHA-256.

The disk is then ready for `scripts\verify-real-wipe.ps1`. Only disk -Disk is written. The log and the robocopy
log go to -Out.

.EXAMPLE
powershell -ExecutionPolicy Bypass -File scripts\refill-disk.ps1 -Disk 11 -Serial <serial> -Size 250059350016 -Source D:\restore\ssd-files -Out D:\tmp\prioritywipe-ssd-quick2
#>
param(
    [Parameter(Mandatory)] [int]$Disk,
    # The serial number as Get-Disk shows it; the disk is refused when it differs.
    [Parameter(Mandatory)] [string]$Serial,
    # The disk's exact size in bytes as Get-Disk shows it.
    [Parameter(Mandatory)] [uint64]$Size,
    # The folder that holds the files to copy back (the copy robocopy made before the disk was erased).
    [Parameter(Mandatory)] [string]$Source,
    [string]$Out = 'D:\tmp\prioritywipe-refill',
    [string]$Label = 'Data',
    # Also replace a disk that still has a partition table (by default only a RAW disk is taken).
    [switch]$Replace,
    # Files compared by SHA-256 after the copy, chosen evenly through the file list.
    [int]$Check = 200
)

$ErrorActionPreference = 'Stop'
$Serial = $Serial.Trim()
$Source = (Resolve-Path $Source).Path.TrimEnd('\')

# Throws before anything is written unless disk -Disk is the disk meant, by serial and size.
function Assert-Disk {
    $d = Get-Disk -Number $Disk -ErrorAction SilentlyContinue
    $problems = @()
    if (-not $d) { $problems += "Get-Disk does not know disk $Disk" }
    else {
        if ("$($d.SerialNumber)".Trim() -ne $Serial) { $problems += "Windows lists disk $Disk with serial '$($d.SerialNumber)', not '$Serial'" }
        if ([uint64]$d.Size -ne $Size) { $problems += "Windows lists disk $Disk with $($d.Size) bytes, not $Size" }
        if ($d.IsBoot -or $d.IsSystem) { $problems += "disk $Disk is a boot or system disk" }
        if ($d.PartitionStyle -ne 'RAW' -and -not $Replace) { $problems += "disk $Disk has a $($d.PartitionStyle) partition table; -Replace would replace it" }
    }
    if ($problems) { throw "Not the disk meant; nothing was written: $($problems -join '; ')." }
    Write-Host "Disk ${Disk}: $($d.FriendlyName), serial '$($d.SerialNumber)', $Size bytes, $($d.PartitionStyle), $($d.OperationalStatus)."
    $d
}

New-Item -ItemType Directory -Force -Path $Out | Out-Null
$log = Join-Path $Out 'refill-disk.log'
Start-Transcript -Path $log -Append | Out-Null
Write-Host "Log: $log"
try {
    if (-not (Test-Path $Source -PathType Container)) { throw "-Source $Source is not a folder." }
    $t = [Diagnostics.Stopwatch]::StartNew()
    $srcFiles = @(Get-ChildItem -LiteralPath $Source -Recurse -File -Force -Attributes !ReparsePoint)
    $srcBytes = ($srcFiles | Measure-Object Length -Sum).Sum
    Write-Host ("Source {0}: {1:N0} files, {2:N1} GB (counted in {3:N0} s)." -f $Source, $srcFiles.Count, ($srcBytes / 1e9), $t.Elapsed.TotalSeconds)
    if ([uint64]$srcBytes + 1GB -gt $Size) { throw "The source does not fit on a $Size byte disk." }

    Write-Host "== 1. The disk"
    $d = Assert-Disk
    if ($d.IsOffline) { Set-Disk -Number $Disk -IsOffline $false }
    if ($d.IsReadOnly) { Set-Disk -Number $Disk -IsReadOnly $false }

    Write-Host "== 2. Partition table and filesystem"
    if ($d.PartitionStyle -ne 'RAW') {
        Write-Host "Replacing the $($d.PartitionStyle) partition table (-Replace)."
        Clear-Disk -Number $Disk -RemoveData -RemoveOEM -Confirm:$false
    }
    Initialize-Disk -Number $Disk -PartitionStyle GPT -Confirm:$false
    $part = New-Partition -DiskNumber $Disk -UseMaximumSize -AssignDriveLetter
    $vol = $part | Format-Volume -FileSystem NTFS -AllocationUnitSize 4096 -NewFileSystemLabel $Label -Confirm:$false
    Start-Sleep -Seconds 2
    $letter = (Get-Partition -DiskNumber $Disk -PartitionNumber $part.PartitionNumber).DriveLetter
    if (-not $letter) { throw "Windows gave the new partition no drive letter." }
    Write-Host ("Volume ${letter}: NTFS '{0}', {1:N1} GB, 4 KiB clusters, partition {2} of {3:N1} GB." -f $vol.FileSystemLabel, ($vol.Size / 1e9), $part.PartitionNumber, ($part.Size / 1e9))

    Write-Host "== 3. Copy"
    $roboLog = Join-Path $Out "robocopy-$letter.log"
    $t = [Diagnostics.Stopwatch]::StartNew()
    # /E all folders, /COPY:DAT /DCOPY:DAT data, attributes and times (no owners or ACLs: the volume is a test
    # disk), /XJ no junctions, /MT:4 four threads, /R:2 /W:2 two short retries, /NP no per-file progress.
    & robocopy.exe $Source "${letter}:\" /E /COPY:DAT /DCOPY:DAT /XJ /MT:4 /R:2 /W:2 /NP /LOG:$roboLog | Out-Null
    $code = $LASTEXITCODE
    Write-Host ("robocopy exit code {0} in {1:N0} s; log {2}" -f $code, $t.Elapsed.TotalSeconds, $roboLog)
    Get-Content $roboLog -Tail 12 | ForEach-Object { Write-Host $_ }
    # Codes 0 to 3 mean copied (1), extra files (2) or both; 8 and above mean failures.
    if ($code -ge 8) { throw "robocopy reported failures (exit $code); see $roboLog." }

    Write-Host "== 4. Check"
    $dstFiles = @(Get-ChildItem -LiteralPath "${letter}:\" -Recurse -File -Force -Attributes !ReparsePoint -ErrorAction SilentlyContinue | Where-Object { $_.FullName -notlike "${letter}:\System Volume Information\*" -and $_.FullName -notlike "${letter}:\`$RECYCLE.BIN\*" })
    $dstBytes = ($dstFiles | Measure-Object Length -Sum).Sum
    Write-Host ("Copy on ${letter}: {0:N0} files, {1:N1} GB." -f $dstFiles.Count, ($dstBytes / 1e9))
    if ($dstFiles.Count -ne $srcFiles.Count -or $dstBytes -ne $srcBytes) {
        throw "The copy differs from the source: $($dstFiles.Count) files / $dstBytes bytes against $($srcFiles.Count) / $srcBytes."
    }
    $sorted = $srcFiles | Sort-Object FullName
    $step = [math]::Max(1, [int][math]::Floor($sorted.Count / [math]::Max($Check, 1)))
    $bad = 0; $checked = 0
    for ($i = 0; $i -lt $sorted.Count -and $checked -lt $Check; $i += $step) {
        $rel = $sorted[$i].FullName.Substring($Source.Length).TrimStart('\')
        $a = (Get-FileHash -LiteralPath $sorted[$i].FullName -Algorithm SHA256).Hash
        $b = (Get-FileHash -LiteralPath (Join-Path "${letter}:\" $rel) -Algorithm SHA256).Hash
        $checked++
        if ($a -ne $b) { $bad++; Write-Host "Differs: $rel" }
    }
    Write-Host ("SHA-256 of {0} files compared, {1} differ." -f $checked, $bad)
    if ($bad) { throw "$bad of $checked compared files differ from the source." }

    $vol = Get-Volume -DriveLetter $letter
    Write-Host ("Done in {0}: ${letter}: holds {1:N1} GB, {2:N1} GB free. Close every window on ${letter}: before the wipe." -f $t.Elapsed.ToString('hh\:mm\:ss'), (($vol.Size - $vol.SizeRemaining) / 1e9), ($vol.SizeRemaining / 1e9))
} catch {
    Write-Host "FAILED: $($_.Exception.Message)"
    throw
} finally {
    Stop-Transcript | Out-Null
}
