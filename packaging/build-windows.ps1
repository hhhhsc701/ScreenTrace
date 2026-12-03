$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

Push-Location (Split-Path -Parent $PSScriptRoot)
try {
    if ((rustc -vV) -notcontains 'host: x86_64-pc-windows-msvc') {
        throw 'The Windows package requires the x86_64-pc-windows-msvc Rust toolchain.'
    }

    $makeAppx = (Get-Command 'makeappx.exe' -ErrorAction SilentlyContinue).Source
    if (-not $makeAppx) {
        $sdk = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
        $makeAppx = Get-ChildItem -Path $sdk -Directory -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -match '^\d+(\.\d+){3}$' } |
            Sort-Object { [version]$_.Name } -Descending |
            ForEach-Object { Join-Path $_.FullName 'x64\makeappx.exe' } |
            Where-Object { Test-Path $_ } |
            Select-Object -First 1
    }
    if (-not $makeAppx) { throw 'Install the Windows SDK to make MakeAppx.exe available.' }

    $makeNsis = (Get-Command 'makensis.exe' -CommandType Application -ErrorAction SilentlyContinue).Source
    if (-not $makeNsis) {
        $makeNsis = Join-Path ${env:ProgramFiles(x86)} 'NSIS\makensis.exe'
        if (-not (Test-Path -LiteralPath $makeNsis)) { throw 'Install NSIS to make makensis.exe available.' }
    }

    cargo test --locked
    if ($LASTEXITCODE -ne 0) { throw 'ScreenTrace tests failed.' }
    cargo build --locked --release
    if ($LASTEXITCODE -ne 0) { throw 'ScreenTrace build failed.' }
    $manifest = Join-Path $PSScriptRoot 'msix\AppxManifest.xml'
    $xml = [xml](Get-Content -Raw $manifest)
    $packageVersion = [version]$xml.Package.Identity.Version
    $baseName = "screentrace_$($packageVersion.ToString(3))_x64"
    $dist = New-Item -ItemType Directory -Force 'dist'
    $stage = New-Item -ItemType Directory -Force (Join-Path 'target' "msix-$([guid]::NewGuid())")
    try {
        $payload = New-Item -ItemType Directory (Join-Path $stage.FullName 'payload')
        Copy-Item $manifest $payload.FullName
        Copy-Item (Join-Path $PSScriptRoot 'msix\Assets') $payload.FullName -Recurse
        Copy-Item 'target\release\screentrace.exe' $payload.FullName
        $msix = Join-Path $stage.FullName "$baseName.msix"
        $setup = Join-Path $stage.FullName "$baseName-setup.exe"
        & $makeAppx pack /o /d $payload.FullName /p $msix
        if ($LASTEXITCODE -ne 0) { throw 'ScreenTrace MSIX packaging failed.' }

        $installer = Join-Path $PSScriptRoot 'windows-setup.nsi'
        & $makeNsis /INPUTCHARSET UTF8 "/DMSIX_PATH=$msix" "/DSETUP_OUTPUT=$setup" "/DPACKAGE_VERSION=$packageVersion" $installer
        if ($LASTEXITCODE -ne 0) { throw 'ScreenTrace EXE packaging failed.' }
        Copy-Item -LiteralPath $setup -Destination $dist.FullName -Force
    }
    finally {
        Remove-Item -LiteralPath $stage.FullName -Recurse -Force
    }
}
finally {
    Pop-Location
}
