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

    cargo test --locked
    if ($LASTEXITCODE -ne 0) { throw 'ScreenTrace tests failed.' }
    cargo build --locked --release
    if ($LASTEXITCODE -ne 0) { throw 'ScreenTrace build failed.' }
    $manifest = Join-Path $PSScriptRoot 'msix\AppxManifest.xml'
    $xml = [xml](Get-Content -Raw $manifest)
    $version = ([version]$xml.Package.Identity.Version).ToString(3)
    $dist = New-Item -ItemType Directory -Force 'dist'
    $output = Join-Path $dist.FullName "screentrace_${version}_x64.msix"
    $stage = New-Item -ItemType Directory -Force (Join-Path 'target' "msix-$([guid]::NewGuid())")
    try {
        Copy-Item $manifest $stage.FullName
        Copy-Item (Join-Path $PSScriptRoot 'msix\Assets') $stage.FullName -Recurse
        Copy-Item 'target\release\screentrace.exe' $stage.FullName
        & $makeAppx pack /o /d $stage.FullName /p $output
        if ($LASTEXITCODE -ne 0) { throw 'ScreenTrace MSIX packaging failed.' }
    }
    finally {
        Remove-Item -LiteralPath $stage.FullName -Recurse -Force
    }
}
finally {
    Pop-Location
}
