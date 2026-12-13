use crate::printer::PrinterDevice;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    io,
    marker::PhantomData,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, OnceLock},
};
use uuid::Uuid;

/// Defines a virtual "print-to-file" device backed by a built-in Windows driver.
///
/// Implement this trait to expose additional file-based drivers. Three built-in providers are
/// shipped: [`PwgRaster`], [`Pdf`] and [`GenericTextOnly`].
pub trait FilePrinterProvider {
    /// Returns the Windows driver name (as accepted by `Add-Printer -DriverName`) to use for the
    /// virtual printer.
    fn driver_name() -> &'static str;
}

/// A built-in [`FilePrinterProvider`] backed by the `Microsoft PWG Raster Class Driver`.
pub struct PwgRaster;
impl FilePrinterProvider for PwgRaster {
    fn driver_name() -> &'static str {
        "Microsoft PWG Raster Class Driver"
    }
}

/// A built-in [`FilePrinterProvider`] backed by the `Microsoft Print To PDF` driver.
pub struct Pdf;
impl FilePrinterProvider for Pdf {
    fn driver_name() -> &'static str {
        "Microsoft Print To PDF"
    }
}

/// A built-in [`FilePrinterProvider`] backed by the `Generic / Text Only` driver: a v3 (GDI)
/// driver, so Windows converts an XPS job to GDI before the driver prints it. It writes each
/// page's text followed by a form feed.
pub struct GenericTextOnly;
impl FilePrinterProvider for GenericTextOnly {
    fn driver_name() -> &'static str {
        "Generic / Text Only"
    }
}

fn ps_quote(s: &str) -> String {
    // PowerShell single-quoted string: escape ' by doubling it.
    format!("'{}'", s.replace('\'', "''"))
}

/// Run a PowerShell script and fail with `io::Error` if PowerShell exits with a non-zero status.
///
/// `context` is prepended to the resulting error message for easier diagnosis.
fn run_powershell(context: &str, script: &str) -> io::Result<()> {
    let status = Command::new("powershell")
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .args(["-NoProfile", "-Command", script])
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "powershell failed during {context}: exit status {status:?}"
        )));
    }
    Ok(())
}

fn printer_name_for(port_path: &str) -> String {
    // printer name = file-device-{pid}-{bs58(sha256(port_path))}
    let hash = Sha256::digest(port_path.as_bytes());
    format!(
        "file-device-{}-{}",
        std::process::id(),
        bs58::encode(hash).into_string()
    )
}

fn make_temp_port_path() -> io::Result<PathBuf> {
    let uuid = Uuid::new_v4();
    let mut p = std::env::temp_dir().canonicalize()?;
    p.push(format!("winprint-file-device-{}.prn", uuid.as_simple()));
    Ok(p)
}

/// PowerShell function `Remove-WinprintDevice <printer> <port>`, shared by the leftover sweep
/// and `Drop`. It removes the printer and then its port.
///
/// `-Name` on `Get-Printer`, `Get-PrinterPort` and `Remove-PrinterPort` is a wildcard pattern,
/// and file-port paths can hold `[`, `]` and `?` (`\\?\` paths). Lookups compare every name with
/// `-eq`, and the port removal passes the name with each wildcard character escaped. The
/// spooler refuses to remove a port that a printer still uses, so each pass removes the printer
/// if it is still listed, reads the printer list again, and removes the port only when no
/// printer uses it. A port that another printer uses is left in place. After the removal the
/// function reads the port list again to confirm the port is gone. It makes at most three passes
/// and then writes a warning.
const REMOVE_DEVICE_FUNCTION: &str = r#"
function Remove-WinprintDevice {
    param([string]$PrinterName, [string]$PortName)
    $pattern = [regex]::Replace($PortName, '[*?\[\]`]', '`$0')
    for ($pass = 1; $pass -le 3; $pass++) {
        # A failed lookup ends the pass with a warning; it never counts as the port being gone.
        try {
            foreach ($p in @(Get-Printer | Where-Object { $_.Name -eq $PrinterName })) {
                try { Remove-Printer -InputObject $p }
                catch { Write-Warning ("Remove-Printer {0} failed: {1}" -f $p.Name, $_.Exception.Message) }
            }
            if (@(Get-Printer | Where-Object { $_.PortName -eq $PortName }).Count -ne 0) { continue }
            if (@(Get-PrinterPort | Where-Object { $_.Name -eq $PortName }).Count -eq 0) { return }
            # File-port names contain path separators; the explicit local server keeps the
            # provider from reading the port name as a server or printer name.
            try { Remove-PrinterPort -Name $pattern -ComputerName $env:COMPUTERNAME }
            catch { Write-Warning ("Remove-PrinterPort {0} failed: {1}" -f $PortName, $_.Exception.Message) }
            if (@(Get-PrinterPort | Where-Object { $_.Name -eq $PortName }).Count -eq 0) { return }
        }
        catch { Write-Warning ("Cleanup of printer port {0} failed: {1}" -f $PortName, $_.Exception.Message) }
    }
    Write-Warning ("Printer port {0} is still present" -f $PortName)
}
"#;

/// Run the one-shot init script: install the driver and sweep away any leftover
/// `file-device-*` printers owned by dead pids. Runs at most once per (process, driver).
fn ensure_driver_and_cleanup(driver: &'static str) -> io::Result<()> {
    static INIT: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let map = INIT.get_or_init(|| Mutex::new(HashSet::new()));
    let mut guard = map.lock().expect("INIT mutex poisoned");
    if guard.contains(driver) {
        return Ok(());
    }
    run_powershell(
        "driver install + leftover cleanup",
        &driver_and_cleanup_script(driver),
    )?;
    guard.insert(driver);
    Ok(())
}

fn driver_and_cleanup_script(driver: &str) -> String {
    // NOTE: keep this script compatible with Windows PowerShell 5.1.
    //
    // Error-handling policy:
    //   * `$ErrorActionPreference = 'Stop'` by default — any unexpected failure aborts the
    //     script with a non-zero exit code.
    //   * Operations where "failure" is a legitimate expected outcome (e.g. "the printer I
    //     just removed is already gone because a sibling process also cleaned it") are wrapped
    //     in `try { ... } catch { Write-Warning ... }` so they are visibly reported but do
    //     not abort the whole sweep.
    format!(
        r#"
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2

# 1. Install the driver if missing.
if (-not (Get-PrinterDriver -Name {driver_q} -ErrorAction SilentlyContinue)) {{
    Add-PrinterDriver -Name {driver_q}
}}

# 2. Scan existing printers and remove leftovers.
#    Minimal base58 decoder (Bitcoin alphabet) adapted from
#    https://gist.github.com/gkostoulias/9e0af1595aaf5e6728443497a7defbe5
function Convert-FromBase58 {{
    param([string]$s)
    $alphabet = '123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz'
    $num = [System.Numerics.BigInteger]::Zero
    foreach ($c in $s.ToCharArray()) {{
        $i = $alphabet.IndexOf($c)
        if ($i -lt 0) {{ return $null }}
        $num = ($num * [System.Numerics.BigInteger]58) + [System.Numerics.BigInteger]$i
    }}
    $bytes = $num.ToByteArray()
    # BigInteger is little-endian; strip the trailing sign byte (if present) and reverse.
    if ($bytes.Length -gt 1 -and $bytes[$bytes.Length - 1] -eq 0) {{
        $bytes = $bytes[0..($bytes.Length - 2)]
    }}
    [array]::Reverse($bytes)
    # Add leading zero bytes for each leading '1' in the input.
    $leading = 0
    foreach ($c in $s.ToCharArray()) {{
        if ($c -eq '1') {{ $leading++ }} else {{ break }}
    }}
    if ($leading -gt 0) {{
        $pad = New-Object byte[] $leading
        $bytes = $pad + $bytes
    }}
    return ,$bytes
}}

{remove_device_fn}

$sha256 = [System.Security.Cryptography.SHA256]::Create()

$printers = Get-Printer | Where-Object {{
    $_.Type -eq 'Local' -and $_.DriverName -eq {driver_q} -and $_.Name -match '^file-device-(\d+)-([1-9A-HJ-NP-Za-km-z]+)$'
}}

foreach ($p in $printers) {{
    $m = [regex]::Match($p.Name, '^file-device-(\d+)-([1-9A-HJ-NP-Za-km-z]+)$')
    $pidValue = [int]$m.Groups[1].Value
    $hashB58  = $m.Groups[2].Value

    # If the owning process is still alive, leave it alone.
    $alive = $true
    try {{ $null = Get-Process -Id $pidValue -ErrorAction Stop }} catch {{ $alive = $false }}
    if ($alive) {{ continue }}

    # Verify bs58(sha256(port)) matches the printer name so that we only remove printers we
    # created. Otherwise: skip and keep going.
    $portName = $p.PortName
    if (-not $portName) {{ continue }}
    $expected = $sha256.ComputeHash([System.Text.Encoding]::UTF8.GetBytes($portName))
    $actual   = Convert-FromBase58 $hashB58
    if ($null -eq $actual -or $actual.Length -ne $expected.Length) {{ continue }}
    $eq = $true
    for ($i = 0; $i -lt $expected.Length; $i++) {{
        if ($actual[$i] -ne $expected[$i]) {{ $eq = $false; break }}
    }}
    if (-not $eq) {{ continue }}

    # Expected-to-possibly-fail operations (racing cleanups, transient spooler state, ...)
    # write warnings so a single stale entry doesn't abort the whole sweep.
    Remove-WinprintDevice $p.Name $portName
    if (Test-Path -LiteralPath $portName) {{
        try {{ Remove-Item -LiteralPath $portName -Force }}
        catch {{ Write-Warning ("Remove-Item {{0}} failed: {{1}}" -f $portName, $_.Exception.Message) }}
    }}
}}
"#,
        driver_q = ps_quote(driver),
        remove_device_fn = REMOVE_DEVICE_FUNCTION,
    )
}

/// A virtual "print-to-file" printer device backed by a built-in Windows driver.
///
/// Each instance installs a freshly-created printer port (a unique temp file) and a printer
/// using the driver supplied by `T`. Dropping the value removes the printer, the port, and the
/// backing temp file. Unlike `null_device`, this type is **not** thread-local or shared — each
/// `FilePrinterDevice` owns its own printer; if you need several, construct several.
///
/// ```no_run
/// use winprint::test_utils::file_device::{FilePrinterDevice, PwgRaster};
///
/// let dev = FilePrinterDevice::<PwgRaster>::new().unwrap();
/// println!("printer: {}", dev.device().name());
/// println!("output:  {}", dev.file_path().display());
/// // ... use dev.device() for printing ...
/// ```
pub struct FilePrinterDevice<T: FilePrinterProvider> {
    device: PrinterDevice,
    port_path: PathBuf,
    _phantom: PhantomData<fn() -> T>,
}

impl<T: FilePrinterProvider> FilePrinterDevice<T> {
    /// Create a new virtual "print-to-file" printer.
    ///
    /// On first call per-process (per driver) this installs the driver and cleans up
    /// leftover printers from previous crashed runs. Subsequent calls only create the port
    /// and printer.
    pub fn new() -> io::Result<Self> {
        let driver = T::driver_name();
        ensure_driver_and_cleanup(driver)?;

        let port_path = make_temp_port_path()?;
        let port_str = port_path
            .to_str()
            .ok_or(io::Error::other("contains non-Unicode chars in path"))?;
        let printer_name = printer_name_for(port_str);

        let script = printer_add_script(&printer_name, port_str, driver);
        run_powershell("add printer", &script)?;

        let device = PrinterDevice::all()
            .map_err(|e| io::Error::other(format!("enumerate printers: {e:?}")))?
            .into_iter()
            .find(|p| p.name() == printer_name)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "virtual printer '{printer_name}' not found after creation (port='{port_str}', driver='{driver}')"
                    ),
                )
            })?;

        Ok(FilePrinterDevice {
            device,
            port_path,
            _phantom: PhantomData,
        })
    }

    /// Returns the underlying [`PrinterDevice`].
    pub fn device(&self) -> &PrinterDevice {
        &self.device
    }

    /// Returns the path to the backing file that the driver spools its output into.
    pub fn file_path(&self) -> &Path {
        &self.port_path
    }
}

fn printer_add_script(printer_name: &str, port_name: &str, driver: &str) -> String {
    // `Add-PrinterPort` can fail with "The specified port already exists" (HRESULT 0x800700b7)
    // for a port name that no earlier call used. The name holds a fresh UUID, so when a port
    // with that name exists after the failure, the script keeps it and adds the printer. When
    // the port does not exist, the script stops with the error. `Get-PrinterPort -Name` reads
    // `[` and `]` as wildcards, so the lookup compares every port's name with `-eq` instead.
    format!(
        r#"
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2
function Test-WinprintPort {{
    @(Get-PrinterPort | Where-Object {{ $_.Name -eq {port_q} }}).Count -ne 0
}}
if (-not (Test-WinprintPort)) {{
    try {{ Add-PrinterPort -Name {port_q} }}
    catch {{
        $addError = $_
        if (-not (Test-WinprintPort)) {{ throw $addError }}
        Write-Warning ("Add-PrinterPort failed, but the port exists: {{0}}" -f $addError.Exception.Message)
    }}
}}
Add-Printer -Name {name_q} -PortName {port_q} -DriverName {driver_q}
"#,
        port_q = ps_quote(port_name),
        name_q = ps_quote(printer_name),
        driver_q = ps_quote(driver),
    )
}

fn printer_cleanup_script(printer_name: &str, port_name: &str) -> String {
    format!(
        r#"
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2
{remove_device_fn}
Remove-WinprintDevice {name_q} {port_q}
"#,
        name_q = ps_quote(printer_name),
        port_q = ps_quote(port_name),
        remove_device_fn = REMOVE_DEVICE_FUNCTION,
    )
}

impl<T: FilePrinterProvider> Drop for FilePrinterDevice<T> {
    fn drop(&mut self) {
        let port_str = self.port_path.to_string_lossy().into_owned();
        let script = printer_cleanup_script(self.device.name(), &port_str);
        // Drop cannot propagate errors.
        let _ = run_powershell("remove printer", &script);
        let _ = std::fs::remove_file(&self.port_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::printer::PrinterDevice;

    fn printer_exists(name: &str) -> bool {
        PrinterDevice::all()
            .unwrap()
            .into_iter()
            .any(|p| p.name() == name)
    }

    fn assert_port_removed(path: &Path) {
        let script = format!(
            r#"
$ErrorActionPreference = 'Stop'
$ports = @(Get-PrinterPort -ErrorAction Stop | Where-Object {{ $_.Name -ceq {port_q} }})
if ($ports.Count -ne 0) {{ throw 'printer port still present after drop' }}
"#,
            port_q = ps_quote(&path.to_string_lossy()),
        );
        run_powershell("verify port removal", &script).unwrap();
    }

    /// Shadows the print cmdlets with a model of the spooler: one port and one printer on it,
    /// named `printer`. Like the real cmdlets, `-Name` on `Get-Printer`, `Get-PrinterPort` and
    /// `Remove-PrinterPort` is a wildcard pattern, and `Remove-PrinterPort` fails while a
    /// printer uses the port. `Remove-Printer` fails for its first `printer_failures` calls, and
    /// `Get-PrinterPort` for its first `$script:portLookupFailures` calls.
    /// `$script:removedInUse` records an attempt to remove the port while it was in use.
    fn spooler_stubs(port: &str, printer: &str, printer_failures: u32) -> String {
        let setup = format!(
            r#"$script:ports = @({port_q})
$script:printers = @([pscustomobject]@{{ Name = {name_q}; PortName = {port_q}; Type = 'Local'; DriverName = 'test driver' }})
$script:printerFailures = {printer_failures}
$script:portLookupFailures = 0
$script:removedInUse = $false
"#,
            port_q = ps_quote(port),
            name_q = ps_quote(printer),
        );
        let stubs = r#"
function Get-Printer {
    [CmdletBinding()] param([string]$Name)
    if ($PSBoundParameters.ContainsKey('Name')) { return @($script:printers | Where-Object { $_.Name -like $Name }) }
    return $script:printers
}
function Remove-Printer {
    [CmdletBinding()] param([Parameter(Mandatory=$true)][object]$InputObject)
    if ($script:printerFailures -gt 0) { $script:printerFailures--; throw 'The printer is busy.' }
    $script:printers = @($script:printers | Where-Object { $_.Name -cne $InputObject.Name })
}
function Get-PrinterPort {
    [CmdletBinding()] param([string]$Name)
    if ($script:portLookupFailures -gt 0) { $script:portLookupFailures--; throw 'The RPC server is unavailable.' }
    $all = @($script:ports | ForEach-Object { [pscustomobject]@{ Name = $_ } })
    if ($PSBoundParameters.ContainsKey('Name')) { return @($all | Where-Object { $_.Name -like $Name }) }
    return $all
}
function Remove-PrinterPort {
    [CmdletBinding(DefaultParameterSetName='Name')]
    param(
        [Parameter(ParameterSetName='Name', Mandatory=$true)][string]$Name,
        [Parameter(ParameterSetName='Object', Mandatory=$true)][object]$InputObject,
        [string]$ComputerName
    )
    if ($PSCmdlet.ParameterSetName -ne 'Name') { throw 'object binding rejected for file port' }
    if ($ComputerName -cne $env:COMPUTERNAME) { throw 'file-port removal requires explicit local server' }
    $matched = @($script:ports | Where-Object { $_ -like $Name })
    if ($matched.Count -eq 0) { throw ('No MSFT_PrinterPort objects found with Name ' + $Name) }
    foreach ($port in $matched) {
        if (@($script:printers | Where-Object { $_.PortName -eq $port }).Count -ne 0) {
            $script:removedInUse = $true
            throw 'The port is in use.'
        }
    }
    $script:ports = @($script:ports | Where-Object { $matched -notcontains $_ })
}
"#;
        format!("{setup}\n{stubs}")
    }

    /// Port paths with spaces, an apostrophe, a comma, `[`, `]` and a `\\?\` prefix.
    const CLEANUP_PORTS: [&str; 4] = [
        r"C:\Temp\test.prn",
        r"C:\Temp\it's a [test], file.prn",
        r"\\?\C:\Temp\test.prn",
        BRACKETED_PORT,
    ];

    #[test]
    fn cleanup_removes_file_ports_on_the_explicit_local_server() {
        // Shadow the print cmdlets: this exercises the real generated script and its
        // parameter binding without installing/deleting a system printer or port.
        for port in CLEANUP_PORTS {
            let script = format!(
                r#"{}
{}
if ($script:printers.Count -ne 0) {{ throw 'printer was not removed' }}
if ($script:ports.Count -ne 0) {{ throw 'port was not removed' }}
"#,
                spooler_stubs(port, "test fixture", 0),
                printer_cleanup_script("test fixture", port)
            );
            run_powershell("quoted-name cleanup regression", &script).unwrap();
        }
    }

    #[test]
    fn cleanup_removes_the_port_once_a_failed_printer_removal_succeeds() {
        for port in CLEANUP_PORTS {
            let script = format!(
                r#"{}
{}
if ($script:removedInUse) {{ throw 'the port was removed while a printer used it' }}
if ($script:printers.Count -ne 0) {{ throw 'printer was not removed' }}
if ($script:ports.Count -ne 0) {{ throw 'port was not removed' }}
"#,
                spooler_stubs(port, "test fixture", 1),
                printer_cleanup_script("test fixture", port)
            );
            run_powershell("cleanup after a failed printer removal", &script).unwrap();
        }
    }

    #[test]
    fn cleanup_keeps_a_port_that_a_printer_still_uses() {
        for port in CLEANUP_PORTS {
            let script = format!(
                r#"{}
{}
if ($script:removedInUse) {{ throw 'the port was removed while a printer used it' }}
if ($script:ports.Count -ne 1) {{ throw 'the port in use was removed' }}
"#,
                spooler_stubs(port, "test fixture", u32::MAX),
                printer_cleanup_script("test fixture", port)
            );
            run_powershell("cleanup with a printer that stays", &script).unwrap();
        }
    }

    #[test]
    fn cleanup_removes_the_port_after_a_failed_port_lookup() {
        let script = format!(
            r#"{}
$script:portLookupFailures = 1
{}
if ($script:printers.Count -ne 0) {{ throw 'printer was not removed' }}
if ($script:ports.Count -ne 0) {{ throw 'port was not removed' }}
"#,
            spooler_stubs(BRACKETED_PORT, "test fixture", 0),
            printer_cleanup_script("test fixture", BRACKETED_PORT)
        );
        run_powershell("cleanup after a failed port lookup", &script).unwrap();
    }

    #[test]
    fn cleanup_keeps_another_printer_on_the_port_and_the_port() {
        for port in CLEANUP_PORTS {
            let script = format!(
                r#"{}
$script:printers += [pscustomobject]@{{ Name = 'other queue'; PortName = {}; Type = 'Local'; DriverName = 'test driver' }}
{}
if ($script:removedInUse) {{ throw 'the port was removed while a printer used it' }}
if (@($script:printers | Where-Object {{ $_.Name -ceq 'test fixture' }}).Count -ne 0) {{ throw 'printer was not removed' }}
if (@($script:printers | Where-Object {{ $_.Name -ceq 'other queue' }}).Count -ne 1) {{ throw 'the other printer was removed' }}
if ($script:ports.Count -ne 1) {{ throw 'the port in use was removed' }}
"#,
                spooler_stubs(port, "test fixture", 0),
                ps_quote(port),
                printer_cleanup_script("test fixture", port)
            );
            run_powershell("cleanup with another printer on the port", &script).unwrap();
        }
    }

    #[test]
    fn the_leftover_sweep_removes_a_dead_process_printer_and_its_port() {
        // The sweep removes a printer whose name carries the hash of its port and whose
        // process is gone. The `Get-Process` stub reports every process as gone.
        for port in CLEANUP_PORTS {
            let script = format!(
                r#"{}
function Get-PrinterDriver {{ [CmdletBinding()] param([string]$Name) return [pscustomobject]@{{ Name = $Name }} }}
function Get-Process {{ [CmdletBinding()] param([int]$Id) throw 'no such process' }}
function Test-Path {{ [CmdletBinding()] param([string]$LiteralPath) return $false }}
{}
if ($script:removedInUse) {{ throw 'the port was removed while a printer used it' }}
if ($script:printers.Count -ne 0) {{ throw 'printer was not removed' }}
if ($script:ports.Count -ne 0) {{ throw 'port was not removed' }}
"#,
                spooler_stubs(port, &printer_name_for(port), 0),
                driver_and_cleanup_script("test driver")
            );
            run_powershell("leftover sweep", &script).unwrap();
        }
    }

    /// A port path with `[` and `]`, which `Get-PrinterPort -Name` reads as wildcards.
    const BRACKETED_PORT: &str = r"\\?\C:\Temp\[build]\test.prn";

    /// Shadows the print cmdlets so that `Add-PrinterPort` fails with "already exists".
    /// `$registers` says whether the port exists once the failed add returns. Like the real
    /// cmdlet, the `Get-PrinterPort` stub matches `-Name` as a wildcard pattern.
    fn stubs_for_a_port_that_fails_to_add(port: &str, registers: bool) -> String {
        let setup = format!(
            "$script:expectedPort = {}; $script:registers = ${registers}; $script:portAdded = $false; $script:printerPort = $null;",
            ps_quote(port)
        );
        let stubs = r#"
function Get-PrinterPort {
    [CmdletBinding()] param([string]$Name)
    $ports = @()
    if ($script:portAdded) { $ports = @([pscustomobject]@{ Name = $script:expectedPort }) }
    if ($PSBoundParameters.ContainsKey('Name')) { return @($ports | Where-Object { $_.Name -like $Name }) }
    return $ports
}
function Add-PrinterPort {
    [CmdletBinding()] param([string]$Name)
    if ($Name -cne $script:expectedPort) { throw 'incorrect port added' }
    $script:portAdded = $script:registers
    throw 'The specified port already exists.'
}
function Add-Printer {
    [CmdletBinding()] param([string]$Name, [string]$PortName, [string]$DriverName)
    $script:printerPort = $PortName
}
"#;
        format!("{setup}\n{stubs}")
    }

    #[test]
    fn a_port_present_after_a_failed_add_still_gets_its_printer() {
        let script = format!(
            "{}\n{}\nif ($script:printerPort -cne $script:expectedPort) {{ throw 'printer was not added on the port' }}",
            stubs_for_a_port_that_fails_to_add(BRACKETED_PORT, true),
            printer_add_script("test fixture", BRACKETED_PORT, "test driver")
        );
        run_powershell("add printer after a failed port add", &script).unwrap();
    }

    #[test]
    fn a_port_missing_after_a_failed_add_stops_with_the_add_error() {
        let script = format!(
            r#"{}
$script:stopped = $false
try {{
{}
}} catch {{
    if ($_.Exception.Message -cne 'The specified port already exists.') {{ throw ('unexpected error: ' + $_.Exception.Message) }}
    $script:stopped = $true
}}
if (-not $script:stopped) {{ throw 'the script did not stop' }}
if ($null -ne $script:printerPort) {{ throw 'a printer was added without its port' }}
"#,
            stubs_for_a_port_that_fails_to_add(BRACKETED_PORT, false),
            printer_add_script("test fixture", BRACKETED_PORT, "test driver")
        );
        run_powershell("add printer after a failed port add", &script).unwrap();
    }

    #[test]
    fn pwg_raster_device_lifetime() {
        let name;
        let path;
        {
            let dev = FilePrinterDevice::<PwgRaster>::new().unwrap();
            name = dev.device().name().to_string();
            path = dev.file_path().to_path_buf();
            assert!(name.starts_with("file-device-"), "unexpected name: {name}");
            assert!(printer_exists(&name), "printer {name} was not created");
        }
        assert!(
            !printer_exists(&name),
            "printer {name} still present after drop"
        );
        assert!(
            !path.exists(),
            "backing file {} still present after drop",
            path.display()
        );
        assert_port_removed(&path);
    }

    #[test]
    fn pdf_device_lifetime() {
        let name;
        let path;
        {
            let dev = FilePrinterDevice::<Pdf>::new().unwrap();
            name = dev.device().name().to_string();
            path = dev.file_path().to_path_buf();
            assert!(printer_exists(&name), "printer {name} was not created");
        }
        assert!(
            !printer_exists(&name),
            "printer {name} still present after drop"
        );
        assert_port_removed(&path);
    }

    #[test]
    fn printer_name_is_stable_for_same_port() {
        let n1 = printer_name_for(r"C:\Temp\foo.prn");
        let n2 = printer_name_for(r"C:\Temp\foo.prn");
        assert_eq!(n1, n2);
        let n3 = printer_name_for(r"C:\Temp\bar.prn");
        assert_ne!(n1, n3);
    }

    #[test]
    fn two_devices_coexist() {
        let a = FilePrinterDevice::<PwgRaster>::new().unwrap();
        let b = FilePrinterDevice::<PwgRaster>::new().unwrap();
        assert_ne!(a.device().name(), b.device().name());
        assert_ne!(a.file_path(), b.file_path());
        assert!(printer_exists(a.device().name()));
        assert!(printer_exists(b.device().name()));
    }
}
