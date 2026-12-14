# Start this test distribution in the tray. A different installation must not silently intercept its launch.
$ErrorActionPreference = 'Stop'
$appPath = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot 'WPods.exe'))
Add-Type -AssemblyName System.Windows.Forms
foreach ($running in Get-Process -Name WPods -ErrorAction SilentlyContinue) {
    try { $runningPath = $running.MainModule.FileName } catch { $runningPath = $null }
    if (-not $runningPath -or -not [StringComparer]::OrdinalIgnoreCase.Equals($runningPath, $appPath)) {
        [System.Windows.Forms.MessageBox]::Show(
            "Un'altra versione di WPods e gia aperta. Scegli Esci/Quit dal suo menu nell'area di notifica, poi riapri questo collegamento. Il servizio Windows puo restare attivo.",
            'WPods - build di prova', 'OK', 'Information') | Out-Null
        exit 1
    }
    # This exact test build is already running; leave it in the tray without activating any window.
    exit 0
}
# --startup keeps the app in the tray. SW_HIDE on this GUI process would hide its first main-window request.
Start-Process -FilePath $appPath -ArgumentList '--startup'
