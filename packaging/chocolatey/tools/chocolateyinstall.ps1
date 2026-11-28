# Installs the portable zip of a PriorityWipe release into the package folder; Chocolatey creates the shims.
# scripts/package-manifests.sh fills in the @...@ fields.
$ErrorActionPreference = 'Stop'
$toolsDir = Split-Path -Parent $MyInvocation.MyCommand.Definition

Install-ChocolateyZipPackage -PackageName $env:ChocolateyPackageName `
  -Url64bit '@REPO@/releases/download/v@VERSION@/prioritywipe-@VERSION@-x86_64-pc-windows-msvc.zip' `
  -Checksum64 '@SHA256_WINDOWS@' -ChecksumType64 'sha256' `
  -UnzipLocation $toolsDir

# The window gets a GUI shim, which does not wait for it to close.
$gui = Join-Path $toolsDir 'prioritywipe-@VERSION@-x86_64-pc-windows-msvc\prioritywipe-gui.exe.gui'
Set-Content -Path $gui -Value '' -Encoding ascii
