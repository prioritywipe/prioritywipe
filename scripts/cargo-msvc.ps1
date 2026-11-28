# Runs cargo inside the "x64 Native Tools" environment of the Visual Studio instance that has the full
# x64 C++ toolset (found with vswhere). Needed on machines where another VS install is picked up first but
# lacks the desktop x64 libraries (link error LNK1104: cannot open file 'msvcrt.lib').
#
#   scripts\cargo-msvc.ps1 build --workspace
#   scripts\cargo-msvc.ps1 -- run -p sp-cli -- list
#   scripts\cargo-msvc.ps1 -- clippy --workspace --all-targets -- -D warnings
#
# Put a `--` right after the script name whenever the cargo arguments contain `-p` or their own `--`:
# PowerShell otherwise binds `-p` to its own parameters and drops the first `--` before the script sees it.
param([Parameter(ValueFromRemainingArguments = $true)][string[]]$CargoArgs)
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
if (-not (Test-Path $vswhere)) { Write-Error 'vswhere.exe not found: install Visual Studio Build Tools with the C++ x64/x86 build tools.'; exit 1 }
$inst = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (-not $inst) { Write-Error 'No Visual Studio instance with the C++ x64/x86 build tools was found.'; exit 1 }
$vc = Join-Path $inst 'VC\Auxiliary\Build\vcvars64.bat'
$joined = ($CargoArgs | ForEach-Object { if ($_ -match '\s') { '"' + $_ + '"' } else { $_ } }) -join ' '
cmd /c "`"$vc`" >nul 2>&1 && cargo $joined"
exit $LASTEXITCODE
