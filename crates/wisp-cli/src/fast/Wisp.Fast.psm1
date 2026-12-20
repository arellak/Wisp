#requires -Version 7.2
# Explicitly imported in the caller's shell. Nothing runs on import.
$script:FastClient = $null
$script:FastProfile = $null

function New-WispFastProcess {
    param([string[]] $Arguments, [switch] $Resident, $Launch)
    $info = [System.Diagnostics.ProcessStartInfo]::new()
    $info.FileName = $script:FastProfile.Exe
    $info.UseShellExecute = $false
    $info.WorkingDirectory = $ExecutionContext.SessionState.Path.CurrentFileSystemLocation.Path
    foreach ($key in @('WISP_AUTOSTART_NAME','DOCKER_HOST','DOCKER_CONTEXT','DOCKER_TLS',
        'DOCKER_TLS_VERIFY','DOCKER_CERT_PATH','DOCKER_API_VERSION','BUILDX_BUILDER',
        'DOCKER_CLI_PLUGIN_EXTRA_DIRS','DOCKER_AUTH_CONFIG','BUILDKIT_HOST',
        'BUILDX_CONFIG','DOCKER_DEFAULT_PLATFORM')) {
        $null = $info.Environment.Remove($key)
    }
    foreach ($item in $script:FastProfile.Env.GetEnumerator()) {
        $info.Environment[$item.Key] = $item.Value
    }
    if ($null -ne $Launch) {
        $info.FileName = $Launch.program
        foreach ($key in $Launch.remove) { $null = $info.Environment.Remove($key) }
        $info.Environment['DOCKER_CONFIG'] = $Launch.config
        $info.Environment['DOCKER_HOST'] = $Launch.host
        $info.ArgumentList.Add('--host')
        $info.ArgumentList.Add($Launch.host)
        # Docker passes the complete argv and console handles to Compose.
        # Fall back only before launch, never on a plugin error or lost reply.
        $compose = $Launch.PSObject.Properties['compose_plugin']
        if ($null -ne $compose -and [IO.File]::Exists($compose.Value) -and [IO.File]::Exists($Launch.program)) {
            $info.FileName = $compose.Value
            $null = $info.Environment.Remove('DOCKER_CLI_PLUGIN_SOCKET')
            $null = $info.Environment.Remove('DOCKER_CLI_PLUGIN_USE_DIAL_STDIO')
            $info.Environment['DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND'] = $Launch.program
        }
    }
    foreach ($arg in $Arguments) { $info.ArgumentList.Add($arg) }
    if ($Resident) {
        $info.RedirectStandardInput = $true
        $info.RedirectStandardOutput = $true
        $info.StandardInputEncoding = [System.Text.UTF8Encoding]::new($false)
        $info.StandardOutputEncoding = [System.Text.UTF8Encoding]::new($false)
        $info.CreateNoWindow = $true
    }
    [System.Diagnostics.Process]::Start($info)
}

function Invoke-WispFastProcess {
    param([string[]] $Arguments, $Launch)
    $proc = New-WispFastProcess -Arguments $Arguments -Launch $Launch
    try {
        $proc.WaitForExit()
        $global:LASTEXITCODE = $proc.ExitCode
    }
    finally { $proc.Dispose() }
}

function Disconnect-WispFastClient {
    if ($null -ne $script:FastClient) {
        $proc = $script:FastClient
        $script:FastClient = $null
        try {
            if (!$proc.HasExited) {
                $proc.StandardInput.Close()
                if (!$proc.WaitForExit(3000)) { $proc.Kill() }
            }
        }
        finally { $proc.Dispose() }
    }
}

function Start-WispFast {
    [CmdletBinding()]
    param(
        [ValidateNotNullOrEmpty()] [string] $Wisp,
        [ValidateNotNullOrEmpty()] [string] $Bundle,
        [string] $ProfileDirectory = (Join-Path $env:LOCALAPPDATA 'Wisp-Fast'),
        [string] $Resources,
        [ValidateSet('wisp-crun','wisp','crun','runc')] [string] $Runtime = 'wisp-crun',
        [ValidateSet('nftables','iptables')] [string] $FirewallBackend = 'nftables',
        [ValidateRange(128,65536)] [int] $EphemeralStorageMiB,
        [switch] $FastDisk,
        [switch] $Egress
    )
    $ErrorActionPreference = 'Stop'
    if ($null -ne $script:FastProfile) { throw 'Stop-WispFast before starting another profile.' }
    $storageMiB = if ($PSBoundParameters.ContainsKey('EphemeralStorageMiB')) { $EphemeralStorageMiB } else { 0 }
    if ($FastDisk -and ($storageMiB -or $Egress)) {
        throw '-FastDisk requires the offline, persistent Fast bundle.'
    }
    $installed = !$PSBoundParameters.ContainsKey('Wisp') -and !$PSBoundParameters.ContainsKey('Bundle')
    if ($installed) {
        if (!$FastDisk -or !$PSScriptRoot -or $PSBoundParameters.ContainsKey('Resources')) {
            throw 'Use Start-WispFast -FastDisk from the installed module, or supply both -Wisp and -Bundle.'
        }
        $Wisp = Join-Path $PSScriptRoot 'wisp.exe'
        $Bundle = Join-Path $PSScriptRoot 'wisp-fast.tar.gz'
        foreach ($file in @('wisp.exe','wispd.exe','wisp-fast.tar.gz','wisp-fast.vhdx','wisp-fast.vhdx.sha256',
                'docker.exe','cli-plugins/docker-buildx.exe','cli-plugins/docker-compose.exe')) {
            if (![IO.File]::Exists((Join-Path $PSScriptRoot $file))) {
                throw 'Missing installed Fast files. Use the Fast installer or supply -Wisp and -Bundle.'
            }
        }
        $Resources = $PSScriptRoot
    } elseif (!$Wisp -or !$Bundle) {
        throw 'Supply both -Wisp and -Bundle for a local build.'
    }
    $exe = (Get-Item -LiteralPath $Wisp).FullName
    $tarball = (Get-Item -LiteralPath $Bundle).FullName
    $dist = if ($Resources) { (Get-Item -LiteralPath $Resources).FullName } else { Split-Path -Parent $tarball }
    if (!$Resources -and (Split-Path -Leaf $dist) -in @('fast','fast-egress')) {
        $dist = Split-Path -Parent $dist
    }
    if (![IO.File]::Exists($exe) -or ![IO.File]::Exists($tarball) -or ![IO.Directory]::Exists($dist)) {
        throw 'Expected an executable, a distro archive and a resource directory.'
    }
    if (!(Test-Path -LiteralPath (Join-Path (Split-Path -Parent $exe) 'wispd.exe') -PathType Leaf)) {
        throw 'Use the experimental wisp.exe next to its matching wispd.exe.'
    }
    if ($storageMiB -and !$PSBoundParameters.ContainsKey('ProfileDirectory')) {
        $ProfileDirectory = Join-Path $env:LOCALAPPDATA 'Wisp-Fast-Ephemeral'
    }
    if ($FastDisk -and !$PSBoundParameters.ContainsKey('ProfileDirectory')) {
        $folder = if ($installed) { 'Wisp-Fast-Installed' } else { 'Wisp-Fast-Disk' }
        $ProfileDirectory = Join-Path $env:LOCALAPPDATA $folder
    }
    $root = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ProfileDirectory)
    $marker = Join-Path $root 'fast-profile.json'
    $docker = Join-Path $root 'docker'
    $Runtime = $Runtime.ToLowerInvariant()
    $FirewallBackend = $FirewallBackend.ToLowerInvariant()
    if (![System.IO.Directory]::Exists($root)) {
        $id = [Guid]::NewGuid().ToString('N')
        $null = [System.IO.Directory]::CreateDirectory($root)
        $config = [System.IO.Directory]::CreateDirectory((Join-Path $root 'config'))
        $null = [System.IO.Directory]::CreateDirectory($docker)
        $identity = ConvertTo-Json -Compress -InputObject @{
            id = $id
            root = $root
            resources = $dist
            runtime = $Runtime
            firewall = $FirewallBackend
            egress = $Egress.IsPresent
            ephemeralStorageMiB = $storageMiB
            fastDisk = $FastDisk.IsPresent
        }
        $clientConfig = ConvertTo-Json -Compress -InputObject @{
            cliPluginsExtraDirs = @((Join-Path $dist 'cli-plugins'))
        }
        $initial = @"
[general]
telemetry = false
[ui]
tray = false
[updates]
check = false
[docker]
manage_context = false
forward_udp = false
inject_host_docker_internal = false
[docker.daemon]
default-runtime = "$Runtime"
firewall-backend = "$FirewallBackend"
[docker.daemon.runtimes.wisp-crun]
runtimeType = "io.containerd.wisp-crun.v2"
"@
        if ($storageMiB) {
            # An automatic idle stop would discard the entire session.
            $initial += "`n[engine]`nidle_timeout = '0'`n"
        }
        # CreateNew never truncates an existing setup, including a racing initializer.
        foreach ($entry in @(
            @{ Path = (Join-Path $config.FullName 'config.toml'); Text = $initial },
            @{ Path = (Join-Path $docker 'config.json'); Text = $clientConfig },
            @{ Path = $marker; Text = $identity }
        )) {
            $file = [System.IO.File]::Open($entry.Path, [System.IO.FileMode]::CreateNew)
            try {
                $bytes = [System.Text.Encoding]::UTF8.GetBytes($entry.Text)
                $file.Write($bytes, 0, $bytes.Length)
            }
            finally { $file.Dispose() }
        }
    }
    if (!(Test-Path -LiteralPath $marker -PathType Leaf)) {
        throw 'Choose a new directory or a profile previously created by Start-WispFast.'
    }
    $profile = ConvertFrom-Json -InputObject ([System.IO.File]::ReadAllText($marker))
    $id = [string] $profile.id
    if ($id -cnotmatch '\A[0-9a-f]{32}\z') { throw 'Invalid fast profile identity.' }
    if ($profile.root -ne $root -or $profile.resources -ne $dist) {
        throw 'Use this profile in its original directory with its original -Resources path.'
    }
    if (![IO.File]::Exists((Join-Path $docker 'config.json')) -or
        ![IO.File]::Exists((Join-Path $root 'config/config.toml'))) {
        throw 'This fast profile is missing its private configuration.'
    }
    if (($PSBoundParameters.ContainsKey('Runtime') -and $profile.runtime -cne $Runtime) -or
        ($PSBoundParameters.ContainsKey('FirewallBackend') -and $profile.firewall -cne $FirewallBackend) -or
        ($profile.egress -isnot [bool]) -or ($profile.egress -ne $Egress.IsPresent)) {
        throw 'Use the original runtime, firewall and -Egress setting or choose a new -ProfileDirectory.'
    }
    # Older markers are persistent. Never opt an existing disk into volatile storage.
    $stored = $profile.PSObject.Properties['ephemeralStorageMiB']
    if (($null -eq $stored -and $storageMiB -ne 0) -or
        ($null -ne $stored -and [int]$stored.Value -ne $storageMiB)) {
        throw 'Use the original -EphemeralStorageMiB setting or choose a new -ProfileDirectory.'
    }
    $disk = $profile.PSObject.Properties['fastDisk']
    if (($null -eq $disk -and $FastDisk) -or
        ($null -ne $disk -and ($disk.Value -isnot [bool] -or $disk.Value -ne $FastDisk.IsPresent))) {
        throw 'Use the original -FastDisk setting or choose a new -ProfileDirectory.'
    }
    if ($storageMiB) {
        Write-Warning 'Ephemeral profile. Stopping the engine discards containers, images, build cache and named volumes. Windows bind mounts persist.'
    }
    $name = "wisp-test-fast-$id"
    $settings = @{
        WISP_HOME = $root
        WISP_IPC_ENDPOINT = "$name-control"
        WISP_DOCKER_PIPE = "$name-docker"
        WISP_DISTRO = $name
        WISP_DISTRO_BUNDLE = $tarball
        WISP_RESOURCES = $dist
        WISP_FAST_EGRESS = if ($Egress) { '1' } else { '0' }
        WISP_FAST_DISK = if ($FastDisk) { '1' } else { '0' }
        WISP_FAST_EPHEMERAL_MIB = [string] $storageMiB
        DOCKER_CONFIG = $docker
    }
    $script:FastProfile = @{ Exe = $exe; Env = $settings }
    try {
        $script:FastClient = New-WispFastProcess -Arguments @('fast','serve','--shell') -Resident
    }
    catch {
        # Nothing was sent and there is no client to shut down.
        $script:FastProfile = $null
        throw
    }
    try {
        Invoke-WispFastLifecycle 'profile-start'
        Write-Verbose "Wisp endpoint npipe:////./pipe/$name-docker"
    }
    catch {
        Disconnect-WispFastClient
        Write-Warning 'Use Stop-WispFast to shut down this profile before retrying.'
        throw
    }
}

function Stop-WispFast {
    $ErrorActionPreference = 'Stop'
    if ($null -ne $script:FastProfile) {
        try {
            if ($null -ne $script:FastClient -and !$script:FastClient.HasExited) {
                Invoke-WispFastLifecycle 'profile-shutdown'
            }
            else {
                Invoke-WispFastProcess -Arguments @('fast','profile-shutdown')
                if ($global:LASTEXITCODE -ne 0) { throw 'Wisp could not shut down the fast profile.' }
            }
        }
        finally { Disconnect-WispFastClient }
        $script:FastProfile = $null
    }
}

function Invoke-WispFastLifecycle {
    param([string] $Operation)
    $request = @($Operation)
    if ($Operation -ceq 'profile-start' -and $script:FastProfile.Env.WISP_FAST_EPHEMERAL_MIB -ne '0') {
        # A previous resident client will decline this request before launching the engine.
        $request += '--ephemeral'
    }
    if ($Operation -ceq 'profile-start' -and $script:FastProfile.Env.WISP_FAST_DISK -eq '1') {
        $request += '--fast-disk'
    }
    $reply = Send-WispFastRequest -Argv $request
    $global:LASTEXITCODE = [int] $reply.code
    if ($reply.fallback) { throw 'Use the matching Wisp Fast client and module.' }
    if ($reply.code -ne 0) {
        throw [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($reply.stderr))
    }
    if ($Operation -ceq 'profile-start') {
        # Older clients only understand 'pipe' followed by raw stdin.
        $script:FastProfile.BinaryPipe = $null -ne $reply.PSObject.Properties['pipe_reply'] -and $reply.pipe_reply -ceq 'WFP1'
    }
}

function Read-WispFastPipeReply {
    param([IO.Stream] $Stream)
    $reader = [IO.BinaryReader]::new($Stream, [Text.Encoding]::UTF8, $true)
    try {
        if ([Text.Encoding]::ASCII.GetString($reader.ReadBytes(4)) -cne 'WFP1') {
            throw 'Invalid binary reply header.'
        }
        $code = $reader.ReadInt32()
        $outSize = $reader.ReadUInt32()
        $errSize = $reader.ReadUInt32()
        if ($code -lt 0 -or ([long] $outSize + $errSize) -gt 8MB) {
            throw 'Invalid binary reply status or size.'
        }
        $stdout = $reader.ReadBytes($outSize)
        $stderr = $reader.ReadBytes($errSize)
        if ($stdout.Length -ne $outSize -or $stderr.Length -ne $errSize) {
            throw 'Truncated binary reply.'
        }
        [pscustomobject] @{ ExitCode = $code; Stdout = $stdout; Stderr = $stderr }
    }
    catch { throw "Fast pipe command outcome unknown. $($_.Exception.Message)" }
    finally { $reader.Dispose() }
}

function Send-WispFastRequest {
    param([string[]] $Argv, [byte[]] $Payload)
    $ErrorActionPreference = 'Stop'
    if ($null -eq $script:FastClient -or $script:FastClient.HasExited) {
        throw 'Run Start-WispFast first.'
    }
    $line = ConvertTo-Json -InputObject $argv -Compress -EscapeHandling EscapeNonAscii
    if ($line.Length -gt 131070) { throw 'Fast request exceeds 128 KiB.' }
    # PowerShell never sends a second request after losing a response.
    $received = $false
    try {
        $script:FastClient.StandardInput.WriteLine($line)
        $script:FastClient.StandardInput.Flush()
        if ($null -ne $Payload -and $Payload.Length -gt 0) {
            $inputStream = $script:FastClient.StandardInput.BaseStream
            $inputStream.Write($Payload, 0, $Payload.Length)
            $inputStream.Flush()
        }
        # Only one request is outstanding. Read the entire binary response
        # directly so the text reader cannot buffer any of its payload.
        if ($Argv[0] -ceq 'pipe-binary') {
            $reply = Read-WispFastPipeReply -Stream $script:FastClient.StandardOutput.BaseStream
        }
        else {
            $answer = $script:FastClient.StandardOutput.ReadLine()
            if ($null -eq $answer) { throw 'Fast client disconnected. Command outcome unknown.' }
            $reply = ConvertFrom-Json -InputObject $answer -ErrorAction Stop
        }
        $received = $true
    }
    finally {
        if (!$received) { Disconnect-WispFastClient }
    }
    return $reply
}

function Invoke-WispFastPipe {
    [CmdletBinding()]
    param(
        # PowerShell's Mandatory collection validator walks every byte.
        [byte[]] $InputBytes,
        [Parameter(Mandatory)] [string[]] $Command
    )
    if ($null -eq $InputBytes) { throw 'Supply -InputBytes, using an empty byte array for empty stdin.' }
    if ($InputBytes.Length -gt 8MB) { throw 'Fast pipe input exceeds 8 MiB.' }
    $size = $InputBytes.Length.ToString([Globalization.CultureInfo]::InvariantCulture)
    if ($null -ne $script:FastProfile -and $script:FastProfile.BinaryPipe) {
        $reply = Send-WispFastRequest -Argv (@('pipe-binary', $size) + $Command) -Payload $InputBytes
        $global:LASTEXITCODE = $reply.ExitCode
        return $reply
    }
    $reply = Send-WispFastRequest -Argv (@('pipe', $size) + $Command) -Payload $InputBytes
    if ($reply.fallback) { throw 'Binary requests cannot be forwarded.' }
    $global:LASTEXITCODE = [int] $reply.code
    [pscustomobject] @{
        ExitCode = [int] $reply.code
        Stdout = [Convert]::FromBase64String($reply.stdout)
        Stderr = [Convert]::FromBase64String($reply.stderr)
    }
}

function Invoke-WispFastStream {
    [CmdletBinding(DefaultParameterSetName='File')]
    param(
        [Parameter(Mandatory)] [string[]] $Command,
        [string] $InputFile,
        [Parameter(Mandatory,ParameterSetName='File')] [string] $OutputFile,
        [Parameter(Mandatory,ParameterSetName='Count')] [switch] $CountOnly
    )
    $ErrorActionPreference = 'Stop'
    $argv = @('stream')
    if ($PSBoundParameters.ContainsKey('InputFile')) {
        $source = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($InputFile)
        $argv += @('--input', $source)
    }
    if ($CountOnly) { $argv += '--count' }
    else {
        $dest = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputFile)
        $argv += @('--output', $dest)
    }
    $reply = Send-WispFastRequest -Argv ($argv + @('--') + $Command)
    if ($reply.fallback) { throw 'Stream requests cannot be forwarded.' }
    $global:LASTEXITCODE = [int] $reply.code
    $errBytes = [Convert]::FromBase64String($reply.stderr)
    if (!$reply.stdout) { throw [Text.Encoding]::UTF8.GetString($errBytes) }
    $counts = ConvertFrom-Json -InputObject ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($reply.stdout)))
    [pscustomobject] @{
        ExitCode = [int] $reply.code
        StdinBytes = [long] $counts.stdin
        StdoutBytes = [long] $counts.stdout
        Stderr = $errBytes
    }
}

function Invoke-WispFastParallel {
    [CmdletBinding()]
    param([Parameter(Mandatory)] [object[]] $Commands)
    if ($Commands.Count -lt 1 -or $Commands.Count -gt 8) { throw 'Supply one to eight command arrays.' }
    $requests = foreach ($command in $Commands) {
        if ($command -isnot [Array]) { throw 'Every command must be a separate array of arguments.' }
        ConvertTo-Json -Compress -InputObject ([string[]] $command) -ErrorAction Stop
    }
    $reply = Send-WispFastRequest -Argv (@('parallel') + $requests)
    $global:LASTEXITCODE = [int] $reply.code
    if ($reply.fallback) { throw 'Parallel requests cannot be forwarded.' }
    if ($reply.stderr) {
        throw [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($reply.stderr))
    }
    $payload = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($reply.stdout))
    $rows = ConvertFrom-Json -InputObject $payload -ErrorAction Stop
    foreach ($row in $rows) {
        [pscustomobject] @{
            ExitCode = [int] $row.code
            Stdout = [Convert]::FromBase64String($row.stdout)
            Stderr = [Convert]::FromBase64String($row.stderr)
        }
    }
}

function Invoke-WispFast {
    if ($null -eq $script:FastClient -or $script:FastClient.HasExited) {
        throw 'Run Start-WispFast first.'
    }
    if ($args.Count -eq 0) { throw 'Supply a Docker command or task.' }
    $argv = [string[]] $args
    if ($argv[0] -cin @('pipe','pipe-binary')) { throw 'Use Invoke-WispFastPipe with an explicit input byte array.' }
    if ($argv[0] -ceq 'stream') { throw 'Use Invoke-WispFastStream with file paths or -CountOnly.' }
    if ($argv[0] -ceq 'build-archive' -and $argv.Length -ge 3) {
        $argv[-1] = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($argv[-1])
    }
    $request = $argv
    if ($argv[0] -ceq 'build') {
        if ($argv.Length -ge 2 -and $argv[1] -ceq '--wisp-shell-v1') {
            throw 'Reserved Fast shell option. Use build with Docker options.'
        }
        # A resident process keeps its original working directory. Send the
        # current one separately and retain the original argv for Docker.
        if ($argv.Length -ge 5 -and $script:FastProfile.Env.WISP_FAST_EGRESS -ceq '0' -and
            !([Environment]::GetEnvironmentVariables().Keys -match '^(DOCKER_|BUILDKIT_|BUILDX_|SOURCE_DATE_EPOCH$|EXPERIMENTAL_BUILDKIT_SOURCE_POLICY$)')) {
            $request = @('build','--wisp-shell-v1',$ExecutionContext.SessionState.Path.CurrentFileSystemLocation.Path) + $argv[1..($argv.Length-1)]
        }
    }
    $reply = Send-WispFastRequest -Argv $request
    if ($reply.fallback -eq $true) {
        if ($null -eq $reply.launch) { throw 'Expected a validated Docker launch from Wisp Fast.' }
        if ($argv[0] -ceq 'forward') { $argv = $argv[1..($argv.Length - 1)] }
        Invoke-WispFastProcess -Arguments $argv -Launch $reply.launch
        return
    }
    $global:LASTEXITCODE = [int] $reply.code
    if ($reply.stderr) {
        [Console]::Error.Write([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($reply.stderr)))
    }
    if ($reply.stdout) {
        $text = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($reply.stdout))
        if ($text.EndsWith([char]10)) { $text = $text.Substring(0, $text.Length - 1).TrimEnd([char]13) }
        $text -split '\r?\n'
    }
}

$ExecutionContext.SessionState.Module.OnRemove = { Disconnect-WispFastClient }
Export-ModuleMember -Function Start-WispFast,Stop-WispFast,Invoke-WispFast,Invoke-WispFastPipe,Invoke-WispFastStream,Invoke-WispFastParallel
