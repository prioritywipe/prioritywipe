<#
.SYNOPSIS
Test files for a real stick or card before `verify-real-flash.ps1`: a keep set and a delete set of JPEG and text
files with a marker in each, written through the mounted volume, the delete set deleted again.

.DESCRIPTION
On drive -Letter (a removable volume the owner gave for the test; nothing else is touched), in a folder `wc-test`:
-Keep JPEGs and text files that stay, then -Delete JPEGs and text files (some in a subfolder) that are deleted
again, so the volume holds recently deleted files with records still in the directory. Every file carries the
marker `WCFLASH-<set>-<n>` in its JPEG comment or on every text line, for a raw search of the images afterwards.
The JPEGs are random noise through System.Drawing, 400 to 1600 pixels a side. The manifest (set, name, bytes,
SHA-256) goes to -Out\fill-<Letter>.csv.

.EXAMPLE
powershell -ExecutionPolicy Bypass -File scripts\fill-flash.ps1 -Letter L -Keep 12 -Delete 30
#>
param(
    [Parameter(Mandatory)] [string]$Letter,
    [int]$Keep = 12,
    [int]$Delete = 30,
    [int]$Seed = 20261105,
    [string]$Out = 'D:\tmp\prioritywipe-flash'
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$Letter = $Letter.TrimEnd(':', '\').ToUpperInvariant()
$root = "${Letter}:\wc-test"
$vol = Get-Volume -DriveLetter $Letter
if ($vol.DriveType -ne 'Removable') { throw "${Letter}: is a $($vol.DriveType) volume, not removable; nothing written." }
New-Item -ItemType Directory -Force -Path $root, "$root\old", $Out | Out-Null
$rand = [Random]::new($Seed)

function Write-Jpeg([string]$Path, [string]$Marker) {
    $w = 400 + $rand.Next(1200); $h = 400 + $rand.Next(1200)
    $bmp = [Drawing.Bitmap]::new($w, $h, [Drawing.Imaging.PixelFormat]::Format24bppRgb)
    $rect = [Drawing.Rectangle]::new(0, 0, $w, $h)
    $data = $bmp.LockBits($rect, [Drawing.Imaging.ImageLockMode]::WriteOnly, $bmp.PixelFormat)
    $bytes = New-Object byte[] ($data.Stride * $h)
    $rand.NextBytes($bytes)
    [Runtime.InteropServices.Marshal]::Copy($bytes, 0, $data.Scan0, $bytes.Length)
    $bmp.UnlockBits($data)
    # The marker as the JPEG comment (APP segment 0xFFFE is what PhotoRec and a raw search see as text).
    $codec = [Drawing.Imaging.ImageCodecInfo]::GetImageEncoders() | Where-Object MimeType -eq 'image/jpeg'
    $params = [Drawing.Imaging.EncoderParameters]::new(1)
    $params.Param[0] = [Drawing.Imaging.EncoderParameter]::new([Drawing.Imaging.Encoder]::Quality, [long]92)
    $ms = [IO.MemoryStream]::new()
    $bmp.Save($ms, $codec, $params)
    $bmp.Dispose()
    $jpeg = $ms.ToArray()
    $comment = [Text.Encoding]::ASCII.GetBytes($Marker)
    $len = $comment.Length + 2
    $segment = [byte[]](0xFF, 0xFE, ($len -shr 8), ($len -band 0xFF)) + $comment
    # After the SOI marker (FF D8), before the first segment.
    [IO.File]::WriteAllBytes($Path, $jpeg[0..1] + $segment + $jpeg[2..($jpeg.Length - 1)])
}

function Write-Text([string]$Path, [string]$Marker) {
    $lines = 2000 + $rand.Next(20000)
    $sb = [Text.StringBuilder]::new()
    for ($i = 0; $i -lt $lines; $i++) { [void]$sb.AppendLine("$Marker line $i the quick brown fox jumps over the lazy dog 0123456789") }
    [IO.File]::WriteAllText($Path, $sb.ToString())
}

$rows = @()
function Add-Set([string]$Set, [int]$Count, [string]$Dir) {
    for ($n = 1; $n -le $Count; $n++) {
        $marker = 'WCFLASH-{0}-{1:D3}' -f $Set, $n
        $jpeg = ($n % 4) -ne 0
        $name = if ($jpeg) { "$marker.jpg" } else { "$marker.txt" }
        $path = Join-Path $Dir $name
        if ($jpeg) { Write-Jpeg $path $marker } else { Write-Text $path $marker }
        $f = Get-Item $path
        $script:rows += [pscustomobject]@{ Set = $Set; Path = $f.FullName.Substring(3); Length = $f.Length; Sha256 = (Get-FileHash $path -Algorithm SHA256).Hash }
    }
}

Add-Set 'keep' $Keep $root
Add-Set 'del' ([int][math]::Ceiling($Delete / 2)) $root
Add-Set 'old' ([int][math]::Floor($Delete / 2)) "$root\old"
$rows | Export-Csv -NoTypeInformation -Path (Join-Path $Out "fill-$Letter.csv")
$total = ($rows | Measure-Object Length -Sum).Sum
Write-Host ("Written {0} files, {1:N1} MB, on ${Letter}: (manifest {2})" -f $rows.Count, ($total / 1MB), (Join-Path $Out "fill-$Letter.csv"))
# The delete set goes: the files of `del` one by one, the folder `old` with its files.
Get-ChildItem $root -File | Where-Object Name -like 'WCFLASH-del-*' | Remove-Item
Remove-Item "$root\old" -Recurse
$left = @(Get-ChildItem $root -Recurse -File)
Write-Host ("Deleted the del and old sets; {0} files kept, {1:N1} MB." -f $left.Count, (($left | Measure-Object Length -Sum).Sum / 1MB))
