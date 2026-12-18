#Requires -Version 7.0
[CmdletBinding()]
param(
    [string] $Destination = (Join-Path $PSScriptRoot '..\runtime'),
    [switch] $IncludeHaas,
    [string] $HaasModelDirectory,
    [switch] $IncludeDenoise,
    [switch] $IncludeLaughter
)
$ErrorActionPreference = 'Stop'
$runtimePath = [IO.Path]::GetFullPath($Destination)
$downloadPath = Join-Path $runtimePath 'downloads'
$speechPath = Join-Path $runtimePath 'speech'
$modelPath = Join-Path $runtimePath 'models'
New-Item -ItemType Directory -Force -Path $downloadPath,$speechPath,$modelPath | Out-Null

# 通常のVAD・RE-USEは既存の配布版を維持。Haas専用DLLは下で別途準備する。
$releaseTag = 'v0.10.1'
$archiveName = 'speech-0.10.1-windows-x64-vulkan.zip'
$archiveHash = 'a8fe0e4b4f463c460e7ace9d38c363bec08b254cac5a7f764b7967af35d4fa1a'

function Get-VerifiedFile {
    param([string] $Uri, [string] $Path, [string] $Hash, [long] $Size = 0)
    if (Test-Path -LiteralPath $Path) {
        $existingHash = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash
        if ($existingHash -ieq $Hash -and ($Size -eq 0 -or (Get-Item -LiteralPath $Path).Length -eq $Size)) { return }
        if ((Split-Path $Path -Leaf) -like 'Haas-*') { throw "既存モデルが配布元と一致しません。退避してから再実行してください: $Path" }
    }
    $partialPath = "$Path.$([guid]::NewGuid()).partial"
    Invoke-WebRequest -Uri $Uri -OutFile $partialPath
    if ((Get-FileHash -LiteralPath $partialPath -Algorithm SHA256).Hash -ine $Hash) { throw "SHA-256 が一致しません: $Path" }
    if ($Size -ne 0 -and (Get-Item -LiteralPath $partialPath).Length -ne $Size) { throw "ファイルサイズが一致しません: $Path" }
    Move-Item -LiteralPath $partialPath -Destination $Path -Force
}

$archivePath = Join-Path $downloadPath $archiveName
Get-VerifiedFile -Uri "https://github.com/nyosegawa/speech.cpp/releases/download/$releaseTag/$archiveName" -Path $archivePath -Hash $archiveHash
if ($IncludeHaas -and (Test-Path -LiteralPath "$speechPath/speech.dll")) {
    $zip = [IO.Compression.ZipFile]::OpenRead($archivePath)
    try {
        $stream = $zip.GetEntry('speech.dll').Open()
        try { $expected = (Get-FileHash -InputStream $stream).Hash } finally { $stream.Dispose() }
        if ((Get-FileHash -LiteralPath "$speechPath/speech.dll").Hash -ne $expected) {
            throw '既存の標準DLLが固定版と異なるため上書きしません。別の準備先を指定してください。'
        }
    } finally { $zip.Dispose() }
} else {
    Expand-Archive -LiteralPath $archivePath -DestinationPath $speechPath -Force
}

# 公開版0.19.0の後に追加されたHaas v1.5対応を固定する。VERSIONの表示だけで判別しない。
function Install-HaasRuntime {
    $revision = '6fe2137264575bbdb18deff5b98dc69f444493b0'
    $ggml = '2e0321200c448d94b3528ff69e432125967a8430'
    $target = Join-Path $runtimePath 'haas-v1.5'
    if (Test-Path -LiteralPath $target) {
        $installed = Get-Content -LiteralPath "$target/build.json" -Raw | ConvertFrom-Json
        if ($installed.revision -ne $revision -or $installed.ggml -ne $ggml -or
            (Get-FileHash -LiteralPath "$target/speech.dll").Hash -ne $installed.sha256) {
            throw "Haas用DLLが既存の記録と一致しません。退避してから再実行してください: $target"
        }
        return $installed
    }
    $vswhere = "${env:ProgramFiles(x86)}/Microsoft Visual Studio/Installer/vswhere.exe"
    $vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 Microsoft.VisualStudio.Component.VC.CMake.Project -property installationPath
    if (!$vs) { throw 'Visual StudioのC++ビルドツールとCMakeが必要です。' }
    $tools = "$vs/Common7/IDE/CommonExtensions/Microsoft/CMake"
    $cmake = "$tools/CMake/bin/cmake.exe"
    $work = [IO.Directory]::CreateTempSubdirectory('TalkRecorder-Haas-').FullName
    try {
        $source = "$work/speech.cpp-$revision"
        foreach ($part in @(
            @{repo='speech.cpp'; rev=$revision; hash='f99193ce11eedbbe410c74da80854fd77adffe22238335852ba70d73f3547b36'},
            @{repo='ggml'; rev=$ggml; hash='a2e4040d80b21a51136f8521de1d58f6318ed577f026909073def9fb09ba4c10'}
        )) {
            $zip = Join-Path $downloadPath "$($part.repo)-$($part.rev).zip"
            Get-VerifiedFile "https://codeload.github.com/nyosegawa/$($part.repo)/zip/$($part.rev)" $zip $part.hash
            [IO.Compression.ZipFile]::ExtractToDirectory($zip, $work)
        }
        Get-ChildItem -LiteralPath "$work/ggml-$ggml" -Force | Copy-Item -Destination "$source/ggml" -Recurse
        Import-Module "$vs/Common7/Tools/Microsoft.VisualStudio.DevShell.dll"
        Enter-VsDevShell -VsInstallPath $vs -SkipAutomaticLocation -DevCmdArguments '-arch=x64 -host_arch=x64' | Out-Null
        & $cmake -S $source -B "$work/build" -G Ninja "-DCMAKE_MAKE_PROGRAM=$tools/Ninja/ninja.exe" -DCMAKE_BUILD_TYPE=Release -DGGML_NATIVE=OFF -DGGML_OPENMP=OFF -DGGML_VULKAN=OFF -DGGML_CCACHE=OFF | Out-Host
        if ($LASTEXITCODE) { throw 'Haas用ランタイムの構成に失敗しました。' }
        & $cmake --build "$work/build" --target speech --parallel 4 | Where-Object { $_ -notmatch 'インクルード ファイル:|including file:' } | Out-Host
        if ($LASTEXITCODE) { throw 'Haas用ランタイムのビルドに失敗しました。' }
        $info = [ordered]@{revision=$revision; ggml=$ggml; api='4.8'; backend='CPU'; sha256=(Get-FileHash -LiteralPath "$work/build/speech.dll").Hash}
        $stage = Join-Path $runtimePath ('.haas-' + [guid]::NewGuid())
        New-Item -Type Directory $stage | Out-Null
        Copy-Item -LiteralPath "$work/build/speech.dll","$source/LICENSE" -Destination $stage
        Copy-Item -LiteralPath "$source/ggml/LICENSE" -Destination "$stage/LICENSE-ggml"
        $info | ConvertTo-Json | Set-Content -LiteralPath "$stage/build.json" -Encoding utf8
        [IO.Directory]::Move($stage,$target)
        return $info
    } finally {
        if ((Split-Path $work -Parent) -eq [IO.Path]::GetTempPath().TrimEnd('\','/') -and (Split-Path $work -Leaf) -like 'TalkRecorder-Haas-*') {
            Remove-Item -LiteralPath $work -Recurse -Force
        }
    }
}

# Haasはspeech.cpp用GGUFの配布元、その他は固定タグのカタログで照合。
$models = @(
    @{ Name='silero-vad-309K-v6.2-F32.gguf'; Repo='sakasegawa/silero-vad-GGUF'; Revision='7fcb7aa2a70c312f8579fc987b3e1cdecf9321ca'; Size=1238624; Hash='2fc312514e5fc4fa4ffd02b25c76a4853fa4130e8fb9777d01502183b01238cb'; Enabled=$true },
    @{ Name='Haas-629M-ja-v1.5-Q8_0.gguf'; Repo='sakasegawa/Haas-ja-v1.5-GGUF'; Revision='49b03ef0ac04da29405bbab3d19248ffc8a51acf'; Size=683840800; Hash='33e969d6609e7f511b2bdadbbe32630ce86ec68f179c9d8ee51639d07aea294b'; Enabled=$IncludeHaas },
    @{ Name='NVIDIA-NemotronLabs-RE-USE-10M-F32.gguf'; Repo='sakasegawa/NVIDIA-NemotronLabs-RE-USE-GGUF'; Revision='117011d06bba5522006f5fcfeadfdb714b58b236'; Size=38519136; Hash='827faf209c6988b9cfd07b08ee7f212a7b2eeb7870a25380df671d55338b3879'; Enabled=$IncludeDenoise },
    @{ Name='NVIDIA-NemotronLabs-RE-USE-10M-laughter-F32.gguf'; Repo='sakasegawa/NVIDIA-NemotronLabs-RE-USE-laughter-GGUF'; Revision='452f2af2f689e3b273bd9c550170217ec4fba978'; Size=38519200; Hash='15715fbb45e1ba3ae45da52c3018f60ef32f4fd48ff278cb14b402f9e12a32bf'; Enabled=$IncludeLaughter }
)
foreach ($model in $models | Where-Object Enabled) {
    $uri = "https://huggingface.co/$($model.Repo)/resolve/$($model.Revision)/$($model.Name)"
    $folder = $modelPath
    if ($model.Name -like 'Haas-*' -and $HaasModelDirectory) {
        $folder = [IO.Path]::GetFullPath($HaasModelDirectory)
        New-Item -ItemType Directory -Force -Path $folder | Out-Null
    }
    Get-VerifiedFile -Uri $uri -Path (Join-Path $folder $model.Name) -Hash $model.Hash -Size $model.Size
}
$manifest = @{ version=$releaseTag; api='4.1'; archive_sha256=$archiveHash; models=@($models | Where-Object Enabled | ForEach-Object {
    [pscustomobject]@{Name=$_.Name;Revision=$_.Revision;Hash=$_.Hash;Size=$_.Size}
}) }
if ($IncludeHaas) {
    $manifest.haas_runtime = Install-HaasRuntime
    if ($HaasModelDirectory) { Write-Output "Haas モデル欄に指定するフォルダー: $HaasModelDirectory" }
}
$manifest | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $runtimePath 'speech-manifest.json') -Encoding utf8
Write-Output "音声ランタイムとモデルを準備しました: $runtimePath"
Write-Output 'Windows GPU ドライバーの Vulkan loader が必要です。録音や OS 設定変更は行っていません。'
