#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$PortableArchive,
    [Parameter(Mandatory)][string]$CommonInstaller,
    [Parameter(Mandatory)][string]$MaintenanceDirectory,
    [Parameter(Mandatory)][string]$Iscc,
    [Parameter(Mandatory)][string]$SignTool,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-fA-F]{64}$')][string]$PublisherCertificateSha256
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$definition = Get-Content -LiteralPath (Join-Path $root 'tool.json') -Raw | ConvertFrom-Json
$version = $definition.version
if ($definition.id -ne 'talk-recorder' -or $definition.appId -ne 'KotorinToys.TalkRecorder' -or
    $version -notmatch '^(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}(?:\.[1-9][0-9]*)?$') {
    throw '製品IDまたは配布版を確認できません'
}
if ((Split-Path -Leaf $PortableArchive) -ne "TalkRecorder-v$version-win-x64.zip") {
    throw 'ポータブルZIPの製品名または版が一致しません'
}

$certificate = @(Get-ChildItem Cert:/CurrentUser/My -CodeSigningCert | Where-Object {
    $_.HasPrivateKey -and [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($_.RawData)) -eq $PublisherCertificateSha256
})
if ($certificate.Count -ne 1) { throw '指定の署名証明書を特定できません' }
$thumbprint = $certificate[0].Thumbprint
$timestampUrl = 'http://timestamp.digicert.com'
$Iscc = (Resolve-Path -LiteralPath $Iscc).Path
$SignTool = (Resolve-Path -LiteralPath $SignTool).Path
$CommonInstaller = (Resolve-Path -LiteralPath $CommonInstaller).Path

function Confirm-ReleaseSignature([string]$Path) {
    & $SignTool verify /pa /tw $Path | Out-Host
    if ($LASTEXITCODE) { throw '署名検証に失敗しました' }
    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Thumbprint -ne $thumbprint -or
        !$signature.TimeStamperCertificate) { throw '発行元またはタイムスタンプが一致しません' }
}

$run = Join-Path $root ("dev/history/v$version/logs/managed-" + [guid]::NewGuid().ToString('N'))
$expanded = Join-Path $run 'expanded'
$assets = Join-Path $run 'assets'
$signed = Join-Path $run 'signed-uninstaller'
New-Item -ItemType Directory -Path $expanded,$assets,$signed | Out-Null
Expand-Archive -LiteralPath $PortableArchive -DestinationPath $expanded
$payload = Join-Path $expanded 'TalkRecorder'
$embedded = Get-Content -LiteralPath (Join-Path $payload 'tool.json') -Raw | ConvertFrom-Json
if ($embedded.version -ne $version -or $embedded.id -ne $definition.id -or $embedded.appId -ne $definition.appId) {
    throw 'ポータブルZIPの製品定義が一致しません'
}
foreach ($name in 'TalkRecorder.exe','TalkRecorder-cli.exe') {
    $info = (Get-Item -LiteralPath (Join-Path $payload $name)).VersionInfo
    if ($info.FileVersion -ne $version -or $info.ProductVersion -ne $version -or
        $info.ProductName -ne 'TalkRecorder' -or $info.OriginalFilename -ne $name) {
        throw "配布する実行ファイルの製品名または版が一致しません: $name"
    }
}
Copy-Item -LiteralPath (Resolve-Path -LiteralPath $MaintenanceDirectory).Path -Destination (Join-Path $payload 'maintenance') -Recurse
foreach ($relative in 'TalkRecorder.exe','TalkRecorder-cli.exe','maintenance/KotorinToys.Maintenance.exe') {
    $binary = Join-Path $payload $relative
    & $SignTool sign /sha1 $thumbprint /fd SHA256 /tr $timestampUrl /td SHA256 $binary | Out-Host
    if ($LASTEXITCODE) { throw "署名に失敗しました: $relative" }
    Confirm-ReleaseSignature $binary
}

$signCommand = '--signtool=developer=$q' + $SignTool + '$q sign /sha1 ' + $thumbprint + ' /fd SHA256 /tr ' + $timestampUrl + ' /td SHA256 $f'
& $Iscc $signCommand '/DProductName=TalkRecorder' "/DProductAppId=$($definition.appId)" "/DProductVersion=$version" `
    "/DPayload=$payload" "/DOutputDirectory=$assets" "/DCommonInstaller=$CommonInstaller" "/DSignedOutput=$signed" `
    (Join-Path $root 'packaging/talkrecorder-managed.iss') 2>&1 |
    Tee-Object -FilePath (Join-Path $run 'iscc.log') | Select-Object -Last 12 | Out-Host
if ($LASTEXITCODE) { throw '署名付きセットアップを作成できません' }

$name = "TalkRecorder-$version-setup.exe"
$setup = Join-Path $assets $name
Confirm-ReleaseSignature $setup
$setupInfo = (Get-Item -LiteralPath $setup).VersionInfo
$fixedVersion = @($setupInfo.FileMajorPart, $setupInfo.FileMinorPart, $setupInfo.FileBuildPart, $setupInfo.FilePrivatePart) -join '.'
$expectedFixedVersion = if ($version.Split('.').Length -eq 3) { "$version.0" } else { $version }
if (([string]$setupInfo.FileVersion).TrimEnd() -ne $version -or
    ([string]$setupInfo.ProductVersion).TrimEnd() -ne $version -or $fixedVersion -ne $expectedFixedVersion) {
    throw 'セットアップの版情報が配布版と一致しません'
}
$sha = (Get-FileHash -LiteralPath $setup -Algorithm SHA256).Hash.ToLowerInvariant()
$manifest = Join-Path $assets 'TalkRecorder-packages.json'
# 既存の台帳識別値を維持し、実際の署名は authenticode に記録する。
[ordered]@{
    schemaVersion = 1
    distributionStatus = 'published'
    packages = @([ordered]@{
        id = $definition.id
        name = $definition.name
        version = $version
        appId = $definition.appId
        file = $name
        sha256 = $sha
        signature = 'unsigned-public-build'
        kind = 'inno'
        authenticode = [ordered]@{
            subject = $certificate[0].Subject
            certificateSha256 = $PublisherCertificateSha256.ToLowerInvariant()
            timestamped = $true
        }
    })
} | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $manifest -Encoding utf8NoBOM
$manifestSha = (Get-FileHash -LiteralPath $manifest -Algorithm SHA256).Hash.ToLowerInvariant()
"$sha  $name", "$manifestSha  TalkRecorder-packages.json" |
    Set-Content -LiteralPath (Join-Path $assets 'TalkRecorder-SHA256SUMS.txt') -Encoding ascii
$assets
