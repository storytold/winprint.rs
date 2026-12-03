$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted') { throw 'Expected a disposable hosted Windows machine' }
$out = New-Item -ItemType Directory -Path brother-results
$package = Join-Path $env:RUNNER_TEMP 'brprc20a.cab'
Invoke-WebRequest -Uri 'https://catalog.s.download.windowsupdate.com/c/msdownload/update/driver/drvs/2023/11/91988898-8f1d-4ac6-aa00-033c8a3f6196_6ed6939b5be63d07f83c748c6671c8a29ac66f1e.cab' -OutFile $package
if ((Get-FileHash $package -Algorithm SHA256).Hash -ne '4FA5E0CD58624AE388E3E678C10B1D248C60084F24A35F372E11CDC4621C7B01') { throw 'Unexpected Brother package' }
$unpacked = New-Item -ItemType Directory -Path (Join-Path $env:RUNNER_TEMP 'brother-driver-files')
expand.exe $package '-F:*' $unpacked.FullName | Out-Null
if ($LASTEXITCODE) { exit $LASTEXITCODE }
$catalog = Get-AuthenticodeSignature (Join-Path $unpacked.FullName 'BRPRC20A.CAT')
$catalog | Select-Object Status,@{name='Signer';expression={$_.SignerCertificate.Subject}} | ConvertTo-Json | Set-Content "$out/signature.json"
if ($catalog.Status -ne 'Valid') { throw "Catalog signature status $($catalog.Status)" }
$inf = Join-Path $unpacked.FullName 'BRPRC20A.INF'
pnputil.exe /add-driver $inf | Tee-Object "$out/staging.txt"
if ($LASTEXITCODE) { exit $LASTEXITCODE }
$model = 'Brother MFC-L3760CDW series'
$installed = @(Get-WindowsDriver -Online | Where-Object { (Split-Path -Leaf $_.OriginalFileName) -ieq 'brprc20a.inf' -and $_.Version -eq '1.5.0.0' })
if ($installed.Count -ne 1) { throw 'Expected one staged Brother 1.5.0.0 INF' }
Start-Service Spooler
Add-PrinterDriver -Name $model -InfPath $installed[0].OriginalFileName
$driver = Get-PrinterDriver -Name $model
$driver | Select-Object Name,MajorVersion,InfPath | ConvertTo-Json | Set-Content "$out/driver.json"
foreach ($case in 'control','candidate') {
    $queue = "Brother ticket $case $env:GITHUB_RUN_ID"
    $capture = Join-Path $out.FullName "$case.prn"
    Add-PrinterPort -Name $capture
    Add-Printer -Name $queue -PortName $capture -DriverName $model
    $registered = Get-Printer -Name $queue
    if ($registered.Shared -or $registered.DriverName -ne $model -or $registered.PortName -ne $capture) { throw 'Unexpected capture destination' }
    $pdf = (Resolve-Path test_data/test_document.pdf).Path
    & "probes/$case.exe" $case $queue $pdf 2>&1 | Tee-Object "$out/$case.log"
    $exitCode = $LASTEXITCODE
    "process_exit=$exitCode" | Add-Content "$out/$case.log"
    if ($case -eq 'candidate' -and $exitCode) { throw "Candidate failed during driver check ($exitCode)" }
    if ($exitCode -eq 0) {
        $limit = [datetime]::UtcNow.AddSeconds(90)
        while (!(Test-Path -LiteralPath $capture) -or (Get-Item -LiteralPath $capture).Length -eq 0 -or (Get-PrintJob -PrinterName $queue)) {
            if ([datetime]::UtcNow -gt $limit) { throw "$case produced no completed output file" }
            Start-Sleep 1
        }
        Get-FileHash -LiteralPath $capture -Algorithm SHA256 | Select-Object Hash,@{n='bytes';e={(Get-Item -LiteralPath $capture).Length}} | ConvertTo-Json | Set-Content "$out/$case-output.json"
    }
}
