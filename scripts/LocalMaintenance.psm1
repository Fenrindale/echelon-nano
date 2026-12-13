Set-StrictMode -Version Latest
$script:leases = @{}

function Enter-LocalMaintenance {
    param([string]$RuntimeRoot, [switch]$TryOnly)
    $key = [IO.Path]::GetFullPath($RuntimeRoot)
    if ($script:leases.ContainsKey($key)) {
        $script:leases[$key].depth++
        return $key
    }
    try {
        $handle = [IO.File]::Open((Join-Path $key 'maintenance.lock'), [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
    } catch [IO.IOException] {
        if ($TryOnly) { return $null }
        throw 'Another Echelon maintenance operation is active.'
    }
    $script:leases[$key] = @{ handle=$handle; depth=1 }
    return $key
}
function Exit-LocalMaintenance {
    param([string]$Lease)
    if ($Lease -and $script:leases.ContainsKey($Lease)) {
        $script:leases[$Lease].depth--
        if ($script:leases[$Lease].depth -eq 0) {
            $script:leases[$Lease].handle.Dispose()
            $script:leases.Remove($Lease)
        }
    }
}
Export-ModuleMember -Function Enter-LocalMaintenance, Exit-LocalMaintenance
