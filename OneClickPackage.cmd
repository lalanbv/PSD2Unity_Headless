@echo off
setlocal EnableExtensions DisableDelayedExpansion

set "PSD2UI_PACKAGE_EXIT=1"
pushd "%~dp0"
if errorlevel 1 goto finish

"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" -NoLogo -NoProfile -NonInteractive -Command ^
    "$ErrorActionPreference = 'Stop';" ^
    "if (-not (Get-Command cargo.exe -ErrorAction SilentlyContinue)) {" ^
    "    throw 'Cargo is required. Install Rust 1.88 or later with the Windows x64 MSVC toolchain.'" ^
    "};" ^
    "$metadataJson = & cargo.exe metadata --locked --no-deps --format-version 1;" ^
    "if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE };" ^
    "$metadata = $metadataJson | ConvertFrom-Json;" ^
    "$package = $metadata.packages | Where-Object name -eq 'psd2ui-headless';" ^
    "if (-not $package) { throw 'Cargo package psd2ui-headless was not found.' };" ^
    "$target = 'x86_64-pc-windows-msvc';" ^
    "& cargo.exe build --locked --release --target $target --target-dir target --bin psd2ui-headless;" ^
    "if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE };" ^
    "Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem;" ^
    "$release = Join-Path (Get-Location).ProviderPath 'release';" ^
    "$releaseInfo = [IO.Directory]::CreateDirectory($release);" ^
    "if ($releaseInfo.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Expected a regular release directory.' };" ^
    "$name = 'PSD2UI-Headless-{0}-win-x64' -f $package.version;" ^
    "$zipName = $name + '.zip';" ^
    "$stage = Join-Path $release ('.package-' + [Guid]::NewGuid().ToString('N'));" ^
    "$bundle = Join-Path $stage $name;" ^
    "$stagedZip = Join-Path $stage $zipName;" ^
    "$stagedHash = $stagedZip + '.sha256';" ^
    "$publishedZip = Join-Path $release $zipName;" ^
    "$publishedHash = $publishedZip + '.sha256';" ^
    "$backupZip = Join-Path $stage 'previous.zip';" ^
    "$backupHash = $backupZip + '.sha256';" ^
    "$keepStage = $false;" ^
    "function Get-Sha256Hex([string] $path) {" ^
    "    $algorithm = [Security.Cryptography.SHA256]::Create();" ^
    "    try {" ^
    "        $stream = [IO.File]::OpenRead($path);" ^
    "        try { [BitConverter]::ToString($algorithm.ComputeHash($stream)).Replace('-', '').ToLowerInvariant() }" ^
    "        finally { $stream.Dispose() }" ^
    "    } finally { $algorithm.Dispose() }" ^
    "};" ^
    "function Publish-File($source, $destination, $backup) {" ^
    "    if ([IO.File]::Exists($destination)) { [IO.File]::Replace($source, $destination, $backup) }" ^
    "    else { [IO.File]::Move($source, $destination) }" ^
    "};" ^
    "[void][IO.Directory]::CreateDirectory($bundle);" ^
    "try {" ^
    "    $exe = Join-Path 'target' (Join-Path $target 'release\psd2ui-headless.exe');" ^
    "    Copy-Item -LiteralPath $exe, 'README.md', 'Invoke-Psd2Ui.ps1' -Destination $bundle;" ^
    "    Copy-Item -LiteralPath 'examples' -Destination $bundle -Recurse;" ^
    "    $checksums = Get-ChildItem -LiteralPath $bundle -File -Recurse -Force | Sort-Object FullName | ForEach-Object {" ^
    "        $relative = $_.FullName.Substring($bundle.Length + 1).Replace('\', '/');" ^
    "        $hash = Get-Sha256Hex $_.FullName;" ^
    "        '{0}  {1}' -f $hash, $relative" ^
    "    };" ^
    "    [IO.File]::WriteAllText((Join-Path $bundle 'SHA256SUMS.txt'), ($checksums -join [char]10) + [char]10);" ^
    "    $archive = [IO.Compression.ZipFile]::Open($stagedZip, [IO.Compression.ZipArchiveMode]::Create);" ^
    "    try {" ^
    "        Get-ChildItem -LiteralPath $bundle -File -Recurse -Force | Sort-Object FullName | ForEach-Object {" ^
    "            $relative = $_.FullName.Substring($stage.Length + 1).Replace('\', '/');" ^
    "            [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $_.FullName, $relative, [IO.Compression.CompressionLevel]::Optimal)" ^
    "        }" ^
    "    } finally { $archive.Dispose() };" ^
    "    $zipHash = Get-Sha256Hex $stagedZip;" ^
    "    [IO.File]::WriteAllText($stagedHash, ('{0}  {1}' -f $zipHash, $zipName) + [char]10);" ^
    "    $lock = [IO.FileStream]::new($publishedZip + '.lock', [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None, 4096, [IO.FileOptions]::DeleteOnClose);" ^
    "    try {" ^
    "        Publish-File $stagedZip $publishedZip $backupZip;" ^
    "        try {" ^
    "            Publish-File $stagedHash $publishedHash $backupHash" ^
    "        } catch {" ^
    "            $keepStage = $true;" ^
    "            if ([IO.File]::Exists($backupZip)) { [IO.File]::Replace($backupZip, $publishedZip, $stagedZip) }" ^
    "            else { [IO.File]::Delete($publishedZip) };" ^
    "            $keepStage = $false;" ^
    "            throw" ^
    "        }" ^
    "    } finally { $lock.Dispose() };" ^
    "    Write-Output ('Package: {0}' -f $publishedZip);" ^
    "    Write-Output ('SHA-256: {0}' -f $publishedHash)" ^
    "} finally {" ^
    "    if ($keepStage) { Write-Warning ('Package recovery files are in {0}' -f $stage) }" ^
    "    else {" ^
    "        $stageInfo = Get-Item -LiteralPath $stage -Force;" ^
    "        if ($stageInfo.PSIsContainer -and $stageInfo.Parent.FullName -eq $release -and -not ($stageInfo.Attributes -band [IO.FileAttributes]::ReparsePoint)) {" ^
    "            Remove-Item -LiteralPath $stageInfo.FullName -Recurse -Force -ErrorAction Continue" ^
    "        }" ^
    "    }" ^
    "}"
set "PSD2UI_PACKAGE_EXIT=%ERRORLEVEL%"
popd

:finish
if /i not "%~1"=="--no-pause" pause
exit /b %PSD2UI_PACKAGE_EXIT%
