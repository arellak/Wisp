# Dot-source in the isolated comparison profile with the shared measurement helpers loaded.
if ($pathType -notin @('docker', 'fast')) { throw 'Expected a Docker or Fast client' }
Confirm-Empty

function Invoke-DockerTransfer {
    param(
        [Diagnostics.ProcessStartInfo] $StartInfo,
        [byte[]] $InputBytes,
        [string] $InputFile,
        [string] $OutputFile,
        [switch] $CountOnly
    )
    $source = $sink = $process = $null
    $errors = [IO.MemoryStream]::new()
    $deadline = [Threading.CancellationTokenSource]::new(90000)
    try {
        $token = $deadline.Token
        if ($InputFile) {
            $source = [IO.File]::OpenRead($InputFile)
        } elseif ($null -ne $InputBytes) {
            $source = [IO.MemoryStream]::new($InputBytes, $false)
        }
        if ($OutputFile) {
            $sink = [IO.File]::Open($OutputFile, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
        } elseif (!$CountOnly) {
            $sink = [IO.MemoryStream]::new()
        }
        $StartInfo.RedirectStandardInput = $null -ne $source
        $process = [Diagnostics.Process]::Start($StartInfo)
        $errTask = $process.StandardError.BaseStream.CopyToAsync($errors, 65536, $token)
        $stdout = $process.StandardOutput.BaseStream
        $stdinBytes = 0L
        $stdoutBytes = 0L
        if ($CountOnly) {
            # Count bytes as they arrive, without retaining a 200 MB reply.
            do {
                $read = $stdout.ReadAtLeastAsync($drainMemory, $drainMemory.Length, $false, $token).AsTask()
                $got = $read.WaitAsync($token).GetAwaiter().GetResult()
                $stdoutBytes += $got
            } while ($got -gt 0)
        } else {
            # A cat process can fill stdout before it has consumed all of stdin.
            $outTask = $stdout.CopyToAsync($sink, 65536, $token)
            if ($null -ne $source) {
                $stdin = $process.StandardInput.BaseStream
                $write = $source.CopyToAsync($stdin, 65536, $token)
                $null = $write.WaitAsync($token).GetAwaiter().GetResult()
                $stdinBytes = $source.Position
                $stdin.Close()
            }
            $null = $outTask.WaitAsync($token).GetAwaiter().GetResult()
            $stdoutBytes = $sink.Position
        }
        $null = $errTask.WaitAsync($token).GetAwaiter().GetResult()
        $null = $process.WaitForExitAsync($token).GetAwaiter().GetResult()
        $reply = $null
        if ($sink -is [IO.MemoryStream]) { $reply = $sink.ToArray() }
        [pscustomobject]@{
            ExitCode = $process.ExitCode
            Stdout = $reply
            Stderr = $errors.ToArray()
            StdinBytes = $stdinBytes
            StdoutBytes = $stdoutBytes
        }
    } finally {
        if ($process -and !$process.HasExited) {
            $process.Kill($true)
            $null = $process.WaitForExit(5000)
        }
        if ($process) { $process.Dispose() }
        if ($source) { $source.Dispose() }
        if ($sink) { $sink.Dispose() }
        $errors.Dispose()
        $deadline.Dispose()
    }
}

function Measure-BinaryTransfer {
    param([string] $Work, [string[]] $Command, [hashtable] $Options, [int] $Scale = 0)
    $clock = [Diagnostics.Stopwatch]::new()
    try {
        if ($pathType -eq 'docker') { $si = Get-DockerProcess $Command }
        $clock.Start()
        if ($pathType -eq 'docker') {
            $result = Invoke-DockerTransfer -StartInfo $si @Options
        } elseif ($Options.ContainsKey('InputBytes')) {
            $result = Invoke-WispFastPipe -Command $Command @Options
        } else {
            $result = Invoke-WispFastStream -Command $Command @Options
        }
        $clock.Stop()
        if ($result.ExitCode -ne 0) {
            throw "$Work failed with exit $($result.ExitCode) $([Text.Encoding]::UTF8.GetString($result.Stderr))"
        }
        if ($Options.ContainsKey('InputBytes')) {
            if ($result.Stdout.Length -ne 4MB -or
                [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($result.Stdout)) -cne $echoSHA) {
                throw "Incorrect binary echo for $Work"
            }
        } elseif ($Options.ContainsKey('CountOnly')) {
            if ($result.StdoutBytes -ne $streamSizes[$Work]) { throw "Incorrect byte count for $Work" }
        } elseif ($Work -eq 'stdin_16MiB') {
            if ($result.StdinBytes -ne 16MB -or [IO.File]::ReadAllText($Options.OutputFile).Trim() -cne '16777216') {
                throw 'Incorrect byte count from wc'
            }
        } elseif ($result.StdinBytes -ne 4MB -or $result.StdoutBytes -ne 4MB -or
                  (Get-FileHash -LiteralPath $Options.OutputFile -Algorithm SHA256).Hash -cne $echoSHA) {
            throw "Incorrect binary file echo for $Work"
        }
        Write-Time $Work $clock.Elapsed.TotalMilliseconds $Scale
    } catch {
        Write-Time $Work $clock.Elapsed.TotalMilliseconds 0 $_.Exception.Message
        throw
    }
}

Save-Usage 'before-binary'
$transferDir = Join-Path $lab 'transfer-files'
$null = New-Item -ItemType Directory -Path $transferDir
$echoBytes = [byte[]]::new(4MB)
[byte[]]$pattern = 0..255
for ($offset = 0; $offset -lt $echoBytes.Length; $offset += $pattern.Length) {
    [Array]::Copy($pattern, 0, $echoBytes, $offset, $pattern.Length)
}
$echoSHA = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($echoBytes))
$echoPath = Join-Path $transferDir 'input.bin'
[IO.File]::WriteAllBytes($echoPath, $echoBytes)
$holderId = Invoke-Check @('run','-d','--network','none','alpine:latest','sleep','1800')
if ($holderId -cnotmatch '^[0-9a-f]{64}$') { throw 'Invalid transfer container identity' }
try {
    for ($round = 0; $round -le $N; $round++) {
        foreach ($kind in @('exec','run')) {
            $cmd = if ($kind -eq 'exec') {
                @('exec','-i',$holderId,'cat')
            } else {
                @('run','--rm','--pull=never','--network','none','-i','alpine:latest','cat')
            }
            $modes = if ($round % 2) { @('pipe','file') } else { @('file','pipe') }
            foreach ($mode in $modes) {
                $options = if ($mode -eq 'pipe') {
                    @{ InputBytes = $echoBytes }
                } else {
                    @{ InputFile = $echoPath; OutputFile = Join-Path $transferDir "copy-$kind-$round.bin" }
                }
                Measure-BinaryTransfer "$kind-4MiB-$mode" $cmd $options
            }
        }
        $null = Measure-Call 'tty' @('exec','-t',$holderId,'sh','-c','test -t 1 && echo ok') '^ok$'
        if ($round % 4 -eq 0) { Save-Usage "binary-$round" }
    }
    $ttyArgs = @('exec','--tty',$holderId,'sh','-c','test -t 1 && test -t 2 && echo stdout && echo stderr >&2 && exit 23')
    $rawArgs = @('exec','-i',$holderId,'sh','-ec','cat; printf abc >&2; exit 23')
    [byte[]]$rawBytes = 0,10,255
    if ($pathType -eq 'docker') {
        $ttyReply = Invoke-DockerTransfer -StartInfo (Get-DockerProcess $ttyArgs)
        $ttyCode = $ttyReply.ExitCode
        $ttyLines = [Text.Encoding]::UTF8.GetString($ttyReply.Stdout).TrimEnd([char[]]"`r`n") -split '\r?\n'
        $proof = Invoke-DockerTransfer -StartInfo (Get-DockerProcess $rawArgs) -InputBytes $rawBytes
    } else {
        $ttyLines = Invoke-WispFast @ttyArgs
        $ttyCode = $global:LASTEXITCODE
        $proof = Invoke-WispFastPipe -Command $rawArgs -InputBytes $rawBytes
    }
    if ($ttyCode -ne 23 -or ($ttyLines -join '|') -cne 'stdout|stderr') {
        throw 'TTY output or status mismatch'
    }
    if ($proof.ExitCode -ne 23 -or [Convert]::ToHexString($proof.Stdout) -cne '000AFF' -or
        [Convert]::ToHexString($proof.Stderr) -cne '616263') {
        throw 'Raw binary output, error, or nonzero status mismatch'
    }
    Write-Host 'TTY terminal output, binary stdout/stderr and status 23 verified.'
} finally {
    $null = Invoke-Check @('rm','-f',$holderId)
}
Confirm-Empty
Save-Usage 'after-binary'

$streamSizes = @{ stdout_16MiB = 16MB; stdout_200MB = 200000000 }
$drainBuffer = [byte[]]::new(1MB)
$drainMemory = [System.Memory[byte]]::new($drainBuffer)
$sixteen = Join-Path $transferDir 'zeros.bin'
$zeroHash = [Security.Cryptography.IncrementalHash]::CreateHash([Security.Cryptography.HashAlgorithmName]::SHA256)
try {
    $zeros = [IO.File]::Open($sixteen, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
    try {
        for ($i = 0; $i -lt 32; $i++) {
            if ($i -lt 16) { $zeros.Write($drainBuffer, 0, $drainBuffer.Length) }
            $zeroHash.AppendData($drainBuffer)
        }
    } finally { $zeros.Dispose() }
    $storageSHA = [Convert]::ToHexString($zeroHash.GetHashAndReset())
} finally { $zeroHash.Dispose() }

for ($round = 0; $round -le $N; $round++) {
    Measure-BinaryTransfer 'stdout_16MiB' @('run','--rm','alpine','head','-c','16777216','/dev/zero') @{ CountOnly = $true } 16
    $textPath = Join-Path $transferDir "wc-$round"
    Measure-BinaryTransfer 'stdin_16MiB' @('run','--rm','-i','alpine','wc','-c') @{ InputFile = $sixteen; OutputFile = $textPath } 16
    Measure-BinaryTransfer 'stdout_200MB' @('run','--rm','alpine','sh','-c','head -c 200000000 /dev/zero') @{ CountOnly = $true } 200
    Confirm-Empty
    Write-Host "Stream cycle $round/$N"
}
Save-Usage 'after-streams'

$bind = Join-Path $transferDir 'bind'
$null = New-Item -ItemType Directory -Path $bind
$volume = $guestName + '-data'
$null = Invoke-Check @('volume','create',$volume)
try {
    foreach ($kind in @('volume','bind')) {
        $mount = if ($kind -eq 'volume') { $volume } else { $bind }
        $common = @('run','--rm','-v',($mount+':/d'),'alpine')
        for ($round = 0; $round -le $N; $round++) {
            $null = Measure-Call ($kind+'_write') ($common+@('dd','if=/dev/zero','of=/d/f','bs=1M','count=32','conv=fsync')) '' 32
            $null = Measure-Call ($kind+'_read') ($common+@('dd','if=/d/f','of=/dev/null','bs=1M')) '' 32
            $check = Invoke-Check ($common+@('sh','-ec','stat -c %s /d/f; sha256sum /d/f'))
            if ($check.Count -ne 2 -or $check[0] -cne '33554432' -or $check[1] -notmatch "^$storageSHA\s+/d/f$") {
                throw "Bad $kind write or checksum"
            }
            if ($kind -eq 'bind' -and (Get-FileHash -LiteralPath (Join-Path $bind 'f') -Algorithm SHA256).Hash -cne $storageSHA) {
                throw 'Windows bind checksum mismatch'
            }
            Confirm-Empty
        }
        Save-Usage "after-$kind"
    }
} finally {
    $null = Invoke-Check @('volume','rm',$volume)
}
Confirm-Empty
Show-Latest 'transfers'
