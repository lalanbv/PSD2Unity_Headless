[CmdletBinding()]
param(
    [Parameter(Position = 0)] [string[]] $InputPath,
    [ValidateSet('Export', 'Build')] [string] $Mode = 'Export',
    [ValidateSet('auto', 'project-safe', 'project-complete', 'digest-resource-names', 'digest-jsxbin')] [string] $Profile = 'auto',
    [string] $Out,
    [string] $PhotoCraft,
    [string] $AssetRoot,
    [switch] $SelectFolder,
    [switch] $NoDialog,
    [switch] $Recursive,
    [switch] $KeepRoot,
    [switch] $IncludeReferences,
    [string[]] $Exclude,
    [switch] $UseSmartObjectCache,
    [switch] $Photoshop,
    [switch] $Offline
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$exe = Join-Path $PSScriptRoot 'psd2ui-headless.exe'
if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) {
    $packageExe = Join-Path $PSScriptRoot 'target\x86_64-pc-windows-msvc\release\psd2ui-headless.exe'
    $localExe = Join-Path $PSScriptRoot 'target\release\psd2ui-headless.exe'
    if ((Test-Path -LiteralPath $packageExe -PathType Leaf) -and
        (!(Test-Path -LiteralPath $localExe -PathType Leaf) -or
         (Get-Item -LiteralPath $packageExe).LastWriteTimeUtc -ge (Get-Item -LiteralPath $localExe).LastWriteTimeUtc)) {
        $exe = $packageExe
    } else {
        $exe = $localExe
    }
}
if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) {
    throw 'psd2ui-headless.exe not found. Run OneClickPackage.cmd or cargo build --locked --release in the tool directory.'
}
if ($Mode -eq 'Export' -and ($PhotoCraft -or $AssetRoot)) {
    throw '-PhotoCraft and -AssetRoot apply only to -Mode Build.'
}
if ($Mode -eq 'Build' -and $Profile -notin @('auto', 'project-safe', 'project-complete')) {
    throw 'Build accepts project-safe or project-complete.'
}
if ($Profile -like 'digest-*' -and $Exclude) {
    throw '-Exclude cannot be used with a Digest profile.'
}

if ($UseSmartObjectCache -and ($Mode -ne 'Export' -or $Profile -like 'digest-*')) {
    throw '-UseSmartObjectCache applies to Export with auto, project-safe, or project-complete.'
}
if ($Photoshop -and ($Mode -ne 'Export' -or $Profile -notin @('auto', 'project-complete'))) {
    throw '-Photoshop requires Export with auto or project-complete.'
}
if ($Offline -and ($Mode -ne 'Export' -or $Photoshop)) {
    throw '-Offline requires Export and cannot be combined with -Photoshop.'
}

if (-not $InputPath) {
    if ($NoDialog) { throw '-InputPath is required with -NoDialog.' }
    Add-Type -AssemblyName System.Windows.Forms
    if ($SelectFolder) {
        $dialog = New-Object System.Windows.Forms.FolderBrowserDialog
        try {
            $dialog.Description = "Select the folder to process in $Mode mode"
            if ($dialog.ShowDialog() -ne 'OK') { exit 0 }
            $InputPath = @($dialog.SelectedPath)
        } finally {
            $dialog.Dispose()
        }
    } else {
        $dialog = New-Object System.Windows.Forms.OpenFileDialog
        try {
            $dialog.Title = "Select one or more inputs for PSD2UI $Mode"
            $dialog.Multiselect = $true
            $dialog.Filter = if ($Mode -eq 'Build') { 'Layout JSON (*.layout.json)|*.layout.json' } else { 'Photoshop PSD (*.psd)|*.psd' }
            if ($dialog.ShowDialog() -ne 'OK') { exit 0 }
            $InputPath = $dialog.FileNames
        } finally {
            $dialog.Dispose()
        }
    }
}

if (-not $Out -and ($Mode -eq 'Build' -or $Profile -eq 'project-complete')) {
    $id = [Guid]::NewGuid().ToString('N').Substring(0, 8)
    $Out = Join-Path $PSScriptRoot ('runs\{0}-{1}-{2}' -f $Mode.ToLowerInvariant(), (Get-Date -Format 'yyyyMMdd-HHmmss'), $id)
}

$arguments = @($Mode.ToLowerInvariant())
if ($Out) { $arguments += @('--out', $Out) }
if ($Profile -ne 'auto') { $arguments += @('--profile', $Profile.ToLowerInvariant()) }
if ($PhotoCraft) { $arguments += @('--photocraft', $PhotoCraft) }
if ($AssetRoot) { $arguments += @('--asset-root', $AssetRoot) }
if ($Recursive) { $arguments += '--recursive' }
if ($KeepRoot) { $arguments += '--keep-root' }
if ($IncludeReferences) { $arguments += '--include-references' }
if ($UseSmartObjectCache) { $arguments += '--use-smart-object-cache' }
if ($Photoshop) { $arguments += '--photoshop' }
if ($Offline) { $arguments += '--offline' }
foreach ($layer in $Exclude) { $arguments += "--exclude=$layer" }
$arguments += '--'
$arguments += $InputPath
& $exe @arguments
exit $LASTEXITCODE
