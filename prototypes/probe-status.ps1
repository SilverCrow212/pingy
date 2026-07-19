<#
.SYNOPSIS
  Probe the routers listed in network-map.html and write status.json for it.

.DESCRIPTION
  The map page cannot probe anything itself: browsers have no raw sockets, so
  ICMP is unavailable to JavaScript entirely. This script is the out-of-band
  producer -- run it, then drag status.json onto the page (or use "Load status").

  It emits THREE states, and the distinction is the entire point:

    up      - replied to ICMP echo
    down    - inside a subnet this machine is attached to, but silent.
              That is a real fault: we had a route and got nothing.
    unknown - outside every local subnet, so never probed at all.

  Every router NATs its own 192.168.x.0/24 behind its WAN uplink, so from any
  single machine exactly one of those subnets is routable. Reporting the rest
  as "down" would paint ~206 of 207 routers as failed on every machine and
  train the reader to ignore red. We refuse to make a claim we cannot support.

  Air-gap clean: no modules, no network egress beyond the pings themselves.

.PARAMETER Scenarios
  Path to a "Export JSON" download from the map page. When given, ONLY routers
  wired to a connection are probed -- the wire is the statement "this is a path
  I care about", so it is also the statement of what to ping. Everything else
  is left out of status.json entirely and renders unstyled on the map.

  The wires live in the page's localStorage, which no script can read, so the
  export is the only way to get them out. Re-export after changing wiring.

  Without this parameter the script falls back to probing every router in the
  inventory.

.PARAMETER Map
  Path to network-map.html. Defaults to the copy beside this script.

.PARAMETER Out
  Path to write. Defaults to status.json beside this script.

.PARAMETER TimeoutMs
  Per-host ICMP timeout. Default 1000.

.EXAMPLE
  .\probe-status.ps1
#>
[CmdletBinding()]
param(
    [string]$Map       = (Join-Path $PSScriptRoot 'network-map.html'),
    [string]$Scenarios,
    [string]$Out       = (Join-Path $PSScriptRoot 'status.json'),
    [int]   $TimeoutMs = 1000
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if (-not (Test-Path $Map)) { throw "Map not found: $Map" }

# ---- routers -------------------------------------------------------------
# The inventory is the single source of truth and it lives in the page, so we
# read it back out rather than keeping a second copy that can drift.
$html  = Get-Content $Map -Raw
$match = [regex]::Match($html, 'const ROUTERS = (\[.*?\]);',
                        [Text.RegularExpressions.RegexOptions]::Singleline)
if (-not $match.Success) { throw "Could not find 'const ROUTERS = [...]' in $Map" }
$routers = $match.Groups[1].Value | ConvertFrom-Json

# ---- local subnets -------------------------------------------------------
function ConvertTo-UInt32Address([string]$ip) {
    $b = ([Net.IPAddress]::Parse($ip)).GetAddressBytes()
    [Array]::Reverse($b)
    [BitConverter]::ToUInt32($b, 0)
}

$subnets = @(
    Get-NetIPAddress -AddressFamily IPv4 |
        # Skip loopback and APIPA: a 169.254.0.0/16 autoconfig address means an
        # adapter with no DHCP lease, not a subnet we can actually reach. Left
        # in, it would call a host "local" and then report it down.
        Where-Object { $_.IPAddress -ne '127.0.0.1' -and
                       $_.PrefixLength -lt 32 -and
                       $_.IPAddress -notlike '169.254.*' } |
        ForEach-Object {
            # Decimal literals, and shift in 64-bit before truncating: in
            # PowerShell 5.1 `0xFFFFFFFF` parses as Int32 -1, and -shl promotes
            # to signed, so the obvious 32-bit spelling fails twice over.
            $mask = if ($_.PrefixLength -eq 0) { [uint32]0 }
                    else { [uint32](([uint64]4294967295 -shl (32 - $_.PrefixLength)) -band 4294967295) }
            [pscustomobject]@{
                Cidr    = "$($_.IPAddress)/$($_.PrefixLength)"
                Network = (ConvertTo-UInt32Address $_.IPAddress) -band $mask
                Mask    = $mask
            }
        }
)

function Test-IsLocal([string]$ip) {
    $a = ConvertTo-UInt32Address $ip
    foreach ($s in $subnets) { if (($a -band $s.Mask) -eq $s.Network) { return $true } }
    return $false
}

Write-Host "Local subnets: $($subnets.Cidr -join ', ')"

# ---- what to probe -------------------------------------------------------
# Distinct addresses only: 13 routers share a LAN gateway with another, and
# pinging the same address repeatedly would tell us nothing new. Those routers
# necessarily report identical status -- an inventory quirk, not a bug here.
if ($Scenarios) {
    if (-not (Test-Path $Scenarios)) { throw "Scenarios export not found: $Scenarios" }
    $export = [IO.File]::ReadAllText((Resolve-Path $Scenarios), [Text.UTF8Encoding]::new($false)) |
              ConvertFrom-Json

    # Connections name routers, and names repeat across floors, so resolve each
    # one inside its own scenario rather than against the global inventory.
    $wired   = New-Object Collections.Generic.HashSet[string]
    $noLan   = New-Object Collections.Generic.HashSet[string]
    $dangling = New-Object Collections.Generic.HashSet[string]
    # Routers, not just addresses: several routers can share one LAN gateway,
    # so the two are different units and the summary must not conflate them.
    $inScope = New-Object Collections.Generic.List[object]
    $seen    = New-Object Collections.Generic.HashSet[string]

    foreach ($sc in $export.scenarios) {
        $byName = @{}
        foreach ($r in $sc.routers) { if (-not $byName.ContainsKey($r.name)) { $byName[$r.name] = $r } }
        foreach ($c in $sc.connections) {
            foreach ($end in @($c.from, $c.to)) {
                if (-not $end -or $end -eq 'device') { continue }   # reserved endpoint
                $r = $byName[$end]
                if     (-not $r)      { [void]$dangling.Add($end) }
                elseif (-not $r.lan)  { [void]$noLan.Add($end) }
                else {
                    [void]$wired.Add($r.lan)
                    # One scenario+name is one router; the same name on another
                    # floor is a different device and counts separately.
                    $uid = "$($sc.building)||$($sc.floor)||$($r.name)"
                    if ($seen.Add($uid)) {
                        $inScope.Add([pscustomobject]@{
                            Building = $sc.building; Floor = $sc.floor
                            Name = $r.name; Lan = $r.lan
                        })
                    }
                }
            }
        }
    }

    $targets = @($wired)
    Write-Host "Wired routers from export: $($targets.Count) address(es)"
    if ($noLan.Count)    { Write-Warning "Wired but no LAN address, skipped: $($noLan -join ', ')" }
    if ($dangling.Count) { Write-Warning "Connection names not found in their scenario: $($dangling -join ', ')" }
    if (-not $targets.Count) {
        Write-Warning "No wired routers with a LAN address. Draw a wire from This Device to a router, re-export, and re-run."
    }
} else {
    $targets = @($routers | Where-Object { $_.lan } | Select-Object -ExpandProperty lan -Unique)
    $inScope = New-Object Collections.Generic.List[object]
    foreach ($r in ($routers | Where-Object { $_.lan })) {
        $inScope.Add([pscustomobject]@{ Name = $r.name; Lan = $r.lan })
    }
    Write-Host "No -Scenarios given: probing the whole inventory ($($targets.Count) addresses)."
}
$hosts   = [ordered]@{}
$ping    = New-Object Net.NetworkInformation.Ping
$n = 0

foreach ($addr in $targets) {
    $n++
    Write-Progress -Activity 'Probing routers' -Status $addr `
                   -PercentComplete (100 * $n / $targets.Count)

    if (-not (Test-IsLocal $addr)) {
        $hosts[$addr] = [ordered]@{ state = 'unknown'; reason = 'outside local subnets' }
        continue
    }
    try {
        $reply = $ping.Send($addr, $TimeoutMs)
        if ($reply.Status -eq 'Success') {
            $hosts[$addr] = [ordered]@{ state = 'up'; rtt_ms = [int]$reply.RoundtripTime }
        } else {
            $hosts[$addr] = [ordered]@{ state = 'down'; reason = "$($reply.Status)" }
        }
    } catch {
        $hosts[$addr] = [ordered]@{ state = 'down'; reason = $_.Exception.Message }
    }
}
Write-Progress -Activity 'Probing routers' -Completed

# ---- write ---------------------------------------------------------------
# `scope` matters to the reader: under "wired" most nodes carry no status at
# all, and the page should say why rather than leave it looking like a bug.
$doc = [ordered]@{
    generated     = (Get-Date).ToString('o')
    source        = 'probe-status.ps1'
    scope         = if ($Scenarios) { 'wired' } else { 'inventory' }
    local_subnets = @($subnets.Cidr)
    hosts         = $hosts
}
# Name the routers actually in scope. Without this the page would attribute an
# address result to every router sharing that address -- wiring one router at
# 192.168.0.1 would silently light up the two others that claim the same
# gateway, asserting a reachability we never tested. Absent (inventory scope)
# means "attribute freely".
if ($Scenarios) {
    $doc.routers = @($inScope | ForEach-Object {
        [ordered]@{ building = $_.Building; floor = $_.Floor; name = $_.Name; lan = $_.Lan }
    })
}
$doc | ConvertTo-Json -Depth 6 | Out-File $Out -Encoding utf8

# Report ROUTERS, matching what the map colors and counts. Addresses are the
# work done, routers are the answer, and several routers can share an address --
# reporting only addresses made the script and the page disagree (1 vs 3).
function Get-StateOf([string]$lan) {
    if ($lan -and $hosts.Contains($lan)) { return $hosts[$lan].state }
    return $null
}
$byState = @{ up = 0; down = 0; unknown = 0 }
foreach ($r in $inScope) {
    $s = Get-StateOf $r.Lan
    if ($s -and $byState.ContainsKey($s)) { $byState[$s]++ }
}

Write-Host ""
Write-Host ("  up      {0,-4} router(s)" -f $byState.up)
Write-Host ("  down    {0,-4} router(s)" -f $byState.down)
Write-Host ("  unknown {0,-4} router(s)  (not probed - no route from this machine)" -f $byState.unknown)
Write-Host ""
Write-Host ("Probed {0} distinct address(es) for {1} router(s) -- several routers can share a LAN gateway." -f $targets.Count, $inScope.Count)
Write-Host "Wrote $Out -- drag it onto network-map.html to color the map."
