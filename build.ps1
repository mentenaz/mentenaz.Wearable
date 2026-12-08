# Builds the native library, then the APK. -Install also puts it on the connected phone.
param([switch]$Install)
$ErrorActionPreference = 'Stop'
if (-not $env:ANDROID_HOME) { $env:ANDROID_HOME = "$env:LOCALAPPDATA\Android\Sdk" }

Push-Location $PSScriptRoot
try {
    cargo ndk -t arm64-v8a -P 26 -o android-app/app/src/main/jniLibs build -p gpui_android_app --release -j 8
    if ($LASTEXITCODE) { throw 'cargo build failed' }
    Set-Location android-app
    $task = if ($Install) { 'installDebug' } else { 'assembleDebug' }
    ./gradlew.bat $task
    if ($LASTEXITCODE) { throw "gradle $task failed" }
} finally {
    Pop-Location
}
