param([Parameter(Mandatory = $true)][string]$PackagePath)

$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSHOME 'Modules\Appx\Appx.psd1')
Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem

$archive = [IO.Compression.ZipFile]::OpenRead($PackagePath)
try {
    $manifestStream = $archive.GetEntry('AppxManifest.xml').Open()
    try {
        $manifest = [xml]::new()
        $manifest.Load($manifestStream)
    }
    finally {
        $manifestStream.Dispose()
    }
}
finally {
    $archive.Dispose()
}

$identity = $manifest.Package.Identity
$application = $manifest.Package.Applications.Application
$processName = [IO.Path]::GetFileNameWithoutExtension($application.Executable)
$sessionId = (Get-Process -Id $PID).SessionId
$currentUser = [Security.Principal.WindowsIdentity]::GetCurrent().Name

function Get-InstalledScreenTrace {
    Appx\Get-AppxPackage -Name $identity.Name | Where-Object { $_.Publisher -eq $identity.Publisher }
}

function Get-RunningScreenTrace($package) {
    $exePath = Join-Path $package.InstallLocation $application.Executable
    Get-Process -Name $processName -IncludeUserName -ErrorAction SilentlyContinue | Where-Object {
        $_.SessionId -eq $sessionId -and $_.UserName -eq $currentUser -and $_.Path -eq $exePath
    }
}

$installOptions = @{ Path = $PackagePath; AllowUnsigned = $true }
$installed = Get-InstalledScreenTrace
$running = @()
$legacyWithoutUpdateListener = @([version]'0.1.1.0', [version]'0.1.3.0', [version]'0.1.3.1')
if ($installed) {
    $targetVersion = [version]$identity.Version
    $needsLegacyShutdown = $installed.Version -in $legacyWithoutUpdateListener
    # The first release resets the version used by development builds.
    if ($targetVersion -eq [version]'0.0.1.0' -and ($needsLegacyShutdown -or $installed.Version -eq [version]'0.1.3.2')) {
        $installOptions.ForceUpdateFromAnyVersion = $true
    }
    if ($installed.Version -lt $targetVersion -or $installOptions.ForceUpdateFromAnyVersion) {
        $running = @(Get-RunningScreenTrace $installed)
    }
}

try {
    foreach ($process in $running) {
        Write-Output 'Closing ScreenTrace for the update.'
        $signal = $null
        $eventName = "Local\ScreenTrace.UpdateShutdown.$($process.Id)"
        $eventRights = [Security.AccessControl.EventWaitHandleRights]::Modify
        if ([Threading.EventWaitHandle]::TryOpenExisting($eventName, $eventRights, [ref]$signal)) {
            try {
                $null = $signal.Set()
                if (-not $process.WaitForExit(10000)) {
                    throw 'ScreenTrace is still finishing its current work. Try the update again once ScreenTrace has closed.'
                }
            }
            finally {
                $signal.Dispose()
            }
        }
        elseif (-not $process.HasExited) {
            if (-not $needsLegacyShutdown) {
                throw 'ScreenTrace has not started its update listener yet. Try the update again shortly.'
            }
            $installOptions.ForceTargetApplicationShutdown = $true
        }
    }

    Appx\Add-AppxPackage @installOptions
}
finally {
    if ($running.Count -gt 0) {
        try {
            $registered = Get-InstalledScreenTrace
            if ($registered -and -not (Get-RunningScreenTrace $registered)) {
                Write-Output 'Reopening ScreenTrace.'
                Start-Process -FilePath (Join-Path $env:WINDIR 'explorer.exe') -ArgumentList "shell:AppsFolder\$($registered.PackageFamilyName)!$($application.Id)"
            }
        }
        catch {
            Write-Warning "Could not reopen ScreenTrace: $($_.Exception.Message)"
        }
    }
}
