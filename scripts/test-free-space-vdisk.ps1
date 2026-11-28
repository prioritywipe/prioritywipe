#Requires -RunAsAdministrator
<#
.SYNOPSIS
End-to-end run of `prioritywipe free-space` on a throwaway VHDX: creates and attaches it, puts an NTFS and a FAT32
volume on it, fills the target volume with kept and deleted files, overwrites its free space through the
volume-lock code path, and checks the result with chkdsk, the volume's dirty bit and the kept files' hashes, while
the other volume stays mounted. Detaches and deletes the VHDX afterwards, also when a step fails or the run is
stopped with Ctrl+C (unless -Keep).

.DESCRIPTION
Only the VHDX file on the host filesystem is ever written. Before the run the script re-reads the disk list and
refuses to go on unless the chosen number is a virtual disk ("Msft Virtual Disk", bus virtual) of the expected size
that carries the two test volumes; the typed confirmation is the disk's serial number, or "disk N" when the device
reports none, as `prioritywipe free-space` asks for it on a terminal.

On NTFS the run applies the NTFS patches (the default): this script is their check under chkdsk.

With -Mode online the run works through the filesystem instead (`free-space --online <letter>:\ --trim`, the MFT
takeover first on NTFS) while the volume stays mounted; the typed confirmation is then the volume's path as given,
and the script also checks that no fill folder is left.

Needs an elevated prompt (diskpart, the volume lock). Everything printed, the output of prioritywipe, chkdsk and
fsutil included, is also kept in a log file (-Log, by default next to the report, one per mode), since an elevated
window may close as soon as the script ends.

.EXAMPLE
scripts\test-free-space-vdisk.ps1
scripts\test-free-space-vdisk.ps1 -Target fat32 -Tier quick -Keep
scripts\test-free-space-vdisk.ps1 -Mode online
#>
param(
    # Where the VHDX file is created.
    [string]$Path = 'D:\tmp\prioritywipe-free-test.vhdx',
    # Maximum size of the expandable VHDX in MB (two volumes and the benchmark).
    [int]$SizeMB = 512,
    # The prioritywipe binary.
    [string]$PriorityWipe = (Join-Path $PSScriptRoot '..\target\debug\prioritywipe.exe'),
    # The volume whose free space is overwritten: ntfs (partition 1) or fat32 (partition 2).
    [ValidateSet('ntfs', 'fat32')]
    [string]$Target = 'ntfs',
    # Tier to run.
    [string]$Tier = 'full',
    # offline: the volume locked and overwritten through the device; online: through the filesystem.
    [ValidateSet('offline', 'online')]
    [string]$Mode = 'offline',
    # Where the report of the run is written (one per mode; a report left from an earlier run is deleted first).
    [string]$Report = "D:\tmp\prioritywipe-free-test-$Mode.json",
    # Where everything the script prints is kept.
    [string]$Log = ([IO.Path]::ChangeExtension($Report, '.log')),
    # Keep the VHDX attached afterwards instead of detaching and deleting it.
    [switch]$Keep
)

$ErrorActionPreference = 'Stop'
# Text piped to prioritywipe (the typed confirmation) without a byte-order mark, which Windows PowerShell 5.1 adds.
$OutputEncoding = [System.Text.UTF8Encoding]::new($false)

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

# Runs a native command (with `2>&1` inside the block) so that its output passes through PowerShell: output a
# program writes straight to the console never reaches the log. $LASTEXITCODE stays as the program left it.
# -Utf8 for prioritywipe, which writes UTF-8 into a pipe; PowerShell decodes piped output with the console's code page,
# which chkdsk and fsutil use.
function Invoke-Native([scriptblock]$Command, [switch]$Utf8) {
    # Windows PowerShell 5.1 would stop at the first line on stderr under 'Stop'.
    $ErrorActionPreference = 'Continue'
    $codePage = [Console]::OutputEncoding
    if ($Utf8) { [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false) }
    try {
        & $Command | ForEach-Object {
            # A line on stderr arrives as an error record; an empty one would print as the exception's type name.
            if ($_ -is [System.Management.Automation.ErrorRecord]) { Write-Host $_.Exception.Message } else { Write-Host "$_" }
        }
    } finally {
        if ($Utf8) { [Console]::OutputEncoding = $codePage }
    }
}

function Get-Letter([string]$Label) {
    $v = Get-Volume -FileSystemLabel $Label -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($v -and $v.DriveLetter) { "$($v.DriveLetter):" } else { $null }
}

$logDir = Split-Path -Parent $Log
if ($logDir -and -not (Test-Path $logDir)) { New-Item -ItemType Directory -Path $logDir | Out-Null }
Start-Transcript -Path $Log -Force | Out-Null
Write-Host "Log: $Log"
try {
    if (-not (Test-Path $PriorityWipe)) { throw "prioritywipe.exe not found at $PriorityWipe; build it first (scripts\cargo-msvc.ps1 -- build -p sp-cli)." }
    if (Test-Path $Path) { throw "$Path already exists. Remove it first (scripts\test-vdisk.ps1 -Path `"$Path`" -Remove), or pass another -Path." }
    $dir = Split-Path -Parent $Path
    if ($dir -and -not (Test-Path $dir)) { New-Item -ItemType Directory -Path $dir | Out-Null }
    Remove-Item $Report -Force -ErrorAction SilentlyContinue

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
    # From here on the VHDX is detached again however the script ends.
    try {
        $fresh = Get-Disks | Where-Object { [int]$_.number -eq $n } | Select-Object -First 1
        $freshSizeOk = $fresh -and ([math]::Abs([double]$fresh.size_bytes - $SizeMB * 1MB) -le ($SizeMB * 1MB * 0.05))
        if (-not $fresh -or $fresh.model -notlike '*Virtual Disk*' -or $fresh.bus -ne 'virtual' -or -not $freshSizeOk -or $fresh.is_system -or $fresh.volumes.Count -gt 0) {
            throw "Disk $n is not an empty virtual disk of $SizeMB MB; nothing was touched."
        }
        Write-Host "Attached as physical disk $n ($($fresh.model), $($fresh.size_bytes) bytes, no volumes)."

        Write-Host "== 2. An NTFS and a FAT32 volume"
        $half = [int](($SizeMB - 16) / 2)
        Invoke-Diskpart @(
            "select disk $n",
            'clean',
            'convert gpt',
            "create partition primary size=$half",
            'format fs=ntfs quick label=FREENTFS',
            'assign',
            'create partition primary',
            'format fs=fat32 quick unit=512 label=FREEFAT',
            'assign'
        ) | Out-Null
        Start-Sleep -Seconds 2
        $ntfs = Get-Letter 'FREENTFS'
        $fat = Get-Letter 'FREEFAT'
        if (-not $ntfs -or -not $fat) {
            throw "The test volumes did not get drive letters."
        }
        $letter = if ($Target -eq 'ntfs') { $ntfs } else { $fat }
        $other = if ($Target -eq 'ntfs') { $fat } else { $ntfs }
        Write-Host "Volumes: $ntfs (NTFS), $fat (FAT32); target $letter, the other one stays mounted."

        Write-Host "== 3. Kept and deleted files on $letter"
        $keepDir = Join-Path $letter 'Keep'
        New-Item -ItemType Directory -Path $keepDir | Out-Null
        New-Item -ItemType Directory -Path (Join-Path $letter 'Gone') | Out-Null
        for ($i = 0; $i -lt 200; $i++) {
            Set-Content -Path (Join-Path $keepDir ("kept file {0:D3} WCK-{0:D5}.txt" -f $i)) -Value (("WCK-{0:D5} kept line " -f $i) * (20 * ($i + 1))) -Encoding ascii
            Set-Content -Path (Join-Path $letter ("Gone\deleted file {0:D3} WCD-{0:D5}.txt" -f $i)) -Value (("WCD-{0:D5} deleted line " -f $i) * (20 * ($i + 1))) -Encoding ascii
            Set-Content -Path (Join-Path $letter ("tiny WCD-9{0:D4}.txt" -f $i)) -Value ("WCD-9{0:D4} small" -f $i) -Encoding ascii
        }
        if ($Target -eq 'ntfs') {
            # An alternate data stream and a hard link on the kept side.
            Set-Content -Path (Join-Path $keepDir 'kept file 000 WCK-00000.txt') -Stream 'extra' -Value 'WCK-STREAM' -Encoding ascii
            New-Item -ItemType HardLink -Path (Join-Path $keepDir 'hard link.txt') -Target (Join-Path $keepDir 'kept file 001 WCK-00001.txt') | Out-Null
        }
        $hashes = Get-ChildItem $keepDir -File | ForEach-Object { [pscustomobject]@{ Name = $_.Name; Hash = (Get-FileHash $_.FullName).Hash } }
        Remove-Item (Join-Path $letter 'Gone') -Recurse -Force
        Get-ChildItem $letter -Filter 'tiny WCD-*' | Remove-Item -Force
        Write-Host "Kept $($hashes.Count) files in $keepDir; deleted 400 files (a folder of 200, and 200 small files)."
        # Let Windows write everything out before the volume is locked.
        Write-VolumeCache -DriveLetter $letter.TrimEnd(':')

        Write-Host "== 4. Check the disk before the run"
        $disk = Get-Disks | Where-Object { [int]$_.number -eq $n } | Select-Object -First 1
        $looksRight = $disk -and $disk.bus -eq 'virtual' -and $disk.model -like '*Virtual Disk*' -and -not $disk.is_system -and ($disk.volumes -contains $ntfs) -and ($disk.volumes -contains $fat)
        Write-Host ("Disk {0}: {1}, serial '{2}', {3} bytes, bus {4}, volumes {5}, system {6}" -f $n, $disk.model, $disk.serial, $disk.size_bytes, $disk.bus, ($disk.volumes -join ' '), $disk.is_system)
        if (-not $looksRight) {
            throw "Disk $n does not look like the test VHDX; nothing was written."
        }
        $token = if ($disk.serial) { $disk.serial } else { "disk $n" }
        # The partition number as prioritywipe counts (GPT entry index plus one, and diskpart puts a Microsoft
        # reserved partition first), found by the target volume's offset in prioritywipe's own scan.
        $offset = [uint64](Get-Partition -DriveLetter $letter.TrimEnd(':')).Offset
        $scan = & $PriorityWipe --json scan $n | ConvertFrom-Json
        if ($LASTEXITCODE -ne 0) { throw "prioritywipe scan of disk $n failed (exit $LASTEXITCODE); nothing was written." }
        $partition = @($scan.layout.partitions | Where-Object { [uint64]$_.offset -eq $offset } | ForEach-Object { $_.number })
        if ($partition.Count -ne 1) { throw "prioritywipe's scan of disk $n shows no partition at offset $offset; nothing was written." }
        $partition = $partition[0]
        Write-Host ("Partitions: {0}; target {1} is partition {2}." -f (($scan.layout.partitions | ForEach-Object { "$($_.number) $($_.type_name) at $($_.offset)" }) -join ', '), $letter, $partition)

        if ($Mode -eq 'online') {
            $root = "$letter\"
            Write-Host "== 5. Dry run of the online mode"
            Invoke-Native -Utf8 { & $PriorityWipe free-space --online $root --tier $Tier --dry-run 2>&1 }

            Write-Host "== 6. prioritywipe free-space --online $root --tier $Tier --trim (confirmation: '$root')"
            Invoke-Native -Utf8 { $root | & $PriorityWipe --report $Report free-space --online $root --tier $Tier --trim 2>&1 }
            $code = $LASTEXITCODE
            Write-Host "free-space exit code: $code"
        } else {
            Write-Host "== 5. Dry run with the deleted files listed"
            Invoke-Native -Utf8 { & $PriorityWipe free-space $n --partition $partition --tier $Tier --dry-run --list-deleted 2>&1 }

            Write-Host "== 6. prioritywipe free-space $n --partition $partition --tier $Tier (confirmation: '$token')"
            Invoke-Native -Utf8 { $token | & $PriorityWipe --report $Report free-space $n --partition $partition --tier $Tier --check-files 2>&1 }
            $code = $LASTEXITCODE
            Write-Host "free-space exit code: $code"
        }

        Write-Host "== 7. After the run"
        Start-Sleep -Seconds 2
        $otherMounted = Test-Path "$other\"
        Write-Host "Other volume $other still mounted: $otherMounted"
        $back = Test-Path "$letter\"
        Write-Host "Target volume $letter mounted again: $back"
        Invoke-Native { & chkdsk $letter /scan 2>&1 }
        $chkdsk = $LASTEXITCODE
        Write-Host "chkdsk exit code: $chkdsk"
        Invoke-Native { & fsutil dirty query $letter 2>&1 }
        $after = Get-ChildItem $keepDir -File | ForEach-Object { [pscustomobject]@{ Name = $_.Name; Hash = (Get-FileHash $_.FullName).Hash } }
        $changed = @(Compare-Object $hashes $after -Property Name, Hash)
        Write-Host ("Kept files changed: {0}" -f $changed.Count)
        $leftover = @(Get-ChildItem "$letter\" -Force -Directory -Filter 'PriorityWipe-free-space-*' -ErrorAction SilentlyContinue)
        Write-Host ("Fill folders left: {0}" -f $leftover.Count)
        if ($Target -eq 'ntfs') {
            $stream = Get-Content -Path (Join-Path $keepDir 'kept file 000 WCK-00000.txt') -Stream 'extra'
            Write-Host "Alternate data stream: $stream"
        }
        if (Test-Path $Report) {
            Write-Host "== Report ($Report)"
            Get-Content $Report
        }
        if (Get-Command winfr -ErrorAction SilentlyContinue) {
            Write-Host "== Windows File Recovery (regular mode) lists:"
            Invoke-Native { & winfr $letter "$env:TEMP\prioritywipe-winfr" /regular /n *WCD-* /a 2>&1 | Select-Object -Last 15 }
        }
    } finally {
        if (-not $Keep) {
            Write-Host "== 8. Detach and delete the VHDX"
            Remove-TestDisk
        } else {
            Write-Host "VHDX kept and attached as disk $n; remove it with scripts\test-vdisk.ps1 -Path `"$Path`" -Remove"
        }
    }
    if ($code -ne 0) { throw "free-space ended with exit code $code" }
    if (-not $otherMounted) { throw "the other volume was unmounted" }
    if ($chkdsk -ne 0) { throw "chkdsk found problems (exit $chkdsk)" }
    if ($changed.Count -ne 0) { throw "kept files changed" }
    if ($leftover.Count -ne 0) { throw "a fill folder was left" }
    Write-Host "END-TO-END FREE-SPACE RUN PASSED ($Mode)"
} catch {
    Write-Host "FAILED: $($_.Exception.Message)"
    throw
} finally {
    Stop-Transcript | Out-Null
}
