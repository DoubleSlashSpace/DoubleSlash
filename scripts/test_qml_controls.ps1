param(
    [string]$QtBin = "C:\Qt\6.8.3\msvc2022_64\bin",
    [string]$TestFile = ""
)

$ErrorActionPreference = "Stop"
$clientRoot = Join-Path $PSScriptRoot "../rust/doubleslash-client"
$temporaryRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("doubleslash-qml-" + [guid]::NewGuid())
$moduleRoot = Join-Path $temporaryRoot "DoubleSlash/Client"
try {
    New-Item -ItemType Directory -Path $moduleRoot -Force | Out-Null
    Copy-Item (Join-Path $clientRoot "tests/qml/qmldir") $moduleRoot
    # Every component the tests in tests/qml instantiate. The directory is run
    # as a whole, so a component missing here fails as "not a type".
    foreach ($component in @("Theme", "Icons", "StyledButton", "StyledTextField",
                             "JumpToCurrentButton", "HistoryAnchor", "BackupWizard",
                             "RoomTree", "RoomTreeMember", "TreeGuides", "CountPill",
                             "VoiceDock", "HangupSquare", "Glyph", "SidebarToggle", "Avatar",
                             "SquareSlider", "SquareSwitch", "IconButton",
                             "SquareBusyIndicator", "SettingsCard", "SettingSwitch",
                             "SupernodeAdminCard", "HostSupernodeWizard", "SettingsSectionHeader",
                             "SquareCheckBox", "StyledButtonBox", "MediaPreviewPanel")) {
        Copy-Item (Join-Path $clientRoot "qml/$component.qml") $moduleRoot
    }
    $env:QT_QUICK_CONTROLS_STYLE = "Material"
    $inputPath = if ($TestFile) { Join-Path $clientRoot "tests/qml/$TestFile" } else { Join-Path $clientRoot "tests/qml" }
    $results = Join-Path $temporaryRoot "results.txt"
    & (Join-Path $QtBin "qmltestrunner.exe") -input $inputPath -import $temporaryRoot -o "$results,txt"
    $testExitCode = $LASTEXITCODE
    if (Test-Path $results) { Get-Content $results }
    if ($testExitCode -ne 0) {
        throw "Qt Quick control tests failed (exit $testExitCode)."
    }
} finally {
    Remove-Item -Recurse -Force $temporaryRoot
}
