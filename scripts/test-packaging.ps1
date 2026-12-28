# Pack a tiny sample project with the portable kit or with a Docker image, and
# check that the installer passes its own `--verify`.
# Used by build-kit.ps1 and the release workflow; runnable locally.
#
#   ./scripts/test-packaging.ps1 -KitDir dist\kit
#   ./scripts/test-packaging.ps1 -Image installway:dev
#   ./scripts/test-packaging.ps1 -Image installway:dev-toolchain -CustomKey
#
# -CustomKey generates a fresh key pair and passes it to the (toolchain) image
# through INSTALLWAY_PRIV_KEY / INSTALLWAY_PUB_KEY.
param(
    [string]$KitDir,
    [string]$Image,
    [switch]$CustomKey
)
$ErrorActionPreference = 'Stop'

function Assert-Exit($desc) {
    if ($LASTEXITCODE -ne 0) { throw "$desc failed (exit $LASTEXITCODE)" }
}

if ([bool]$KitDir -eq [bool]$Image) { throw 'Pass exactly one of -KitDir or -Image' }
if ($CustomKey -and -not $Image) { throw '-CustomKey needs -Image' }
if ($KitDir) { $KitDir = (Resolve-Path $KitDir).Path }

$root = Resolve-Path (Join-Path $PSScriptRoot '..')
# RUNNER_TEMP on CI: GetTempPath() can be an 8.3 short path, which Docker mounts reject.
$tempBase = if ($env:RUNNER_TEMP) { $env:RUNNER_TEMP } else { [System.IO.Path]::GetTempPath() }
$work = Join-Path $tempBase "installway-pkgtest-$PID"
New-Item -ItemType Directory -Force $work | Out-Null
try {
    $dockerEnv = @()
    if ($CustomKey) {
        Write-Host '== keygen (custom key) =='
        docker run --rm -v "${work}:C:\work" --entrypoint 'C:\src\target\release\installer_builder.exe' $Image keygen --out 'C:\work\keys'
        Assert-Exit 'keygen'
        $priv = (Get-Content (Join-Path $work 'keys\priv.key')).Trim()
        $pub = (Get-Content (Join-Path $work 'keys\pub.key')).Trim()
        $dockerEnv = @('-e', "INSTALLWAY_PRIV_KEY=$priv", '-e', "INSTALLWAY_PUB_KEY=$pub")
    }

    Write-Host '== pack =='
    $project = Join-Path $work 'project'
    New-Item -ItemType Directory -Force (Join-Path $project 'app\bin') | Out-Null
    Copy-Item (Join-Path $root 'test\v1.0\bin\app.exe') (Join-Path $project 'app\bin\app.exe')
    'hello' | Set-Content (Join-Path $project 'app\readme.txt')
    @(
        'product      = "Packaging Test"'
        'product_id   = "pkgtest"'
        'publisher    = "Installway"'
        'to_version   = "1.0.0"'
        'input        = "app"'
        'exe          = "bin/app.exe"'
        'out          = "out/setup.exe"'
        'skip_license = true'
    ) | Set-Content (Join-Path $project 'installway.toml')

    if ($KitDir) {
        Push-Location $project
        try { & (Join-Path $KitDir 'pack.ps1') }
        finally { Pop-Location }
    } else {
        docker run --rm -v "${project}:C:\work" @dockerEnv $Image
    }
    Assert-Exit 'pack'

    & (Join-Path $project 'out\setup.exe') --verify | Out-Host
    Assert-Exit 'setup.exe --verify'

    Write-Host 'PACKAGING OK'
}
finally {
    Remove-Item -Recurse -Force $work -ErrorAction Ignore
}
