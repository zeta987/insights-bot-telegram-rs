# Run from PowerShell 7. The only credentials used here belong to the disposable database.
[CmdletBinding()]
param(
    [ValidateSet('start','test','check','stop','build','clippy','go','fmt','inspect')]
    [string] $Action = 'test',
    [string] $Options = '',
    [ValidateSet('normal','missing','bad-password','unreachable')]
    [string] $Probe = 'normal',
    [string] $GoDir,
    [string] $GoPackage,
    [string] $GoTest
)
$ErrorActionPreference = 'Stop'
# Each integration test links a separate copy of the client stack on Windows.
$env:CARGO_BUILD_JOBS = '2'
# Every matrix test creates private databases and simultaneous connections.
$env:RUST_TEST_THREADS = '4'
$CargoArgs = @($Options.Split(' ', [StringSplitOptions]::RemoveEmptyEntries))
Set-Location -LiteralPath (Split-Path -Parent $PSScriptRoot)
$pgName = 'ib-port-pg'
$redisName = 'ib-port-redis'
$ownerLabel = 'ib.parity=go-91184ab'
$pgPort = 55432
$redisPort = 56379
function Invoke-FixtureDocker {
    & docker @args
    $result = $LASTEXITCODE
    if ($result -ne 0) { throw "Test container command failed ($result)" }
}
function Confirm-FixtureContainer([string] $Name, [int] $HostPort, [int] $Port) {
    $id = Invoke-FixtureDocker ps -q --no-trunc --filter "name=^/$Name$" --filter "label=$ownerLabel"
    if (!$id -or ($id -notmatch '^[a-f0-9]{64}$')) { throw "Missing owned $Name" }
    $binding = Invoke-FixtureDocker port $id "$Port/tcp"
    if ($binding -ne "127.0.0.1:$HostPort") { throw "Unexpected port binding for $Name" }
    return $id
}
if ($Action -eq 'start') {
    $env:POSTGRES_PASSWORD = [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(24))
    Invoke-FixtureDocker run -d --name $pgName --label $ownerLabel -e POSTGRES_PASSWORD -p "127.0.0.1:$($pgPort):5432" postgres:16-alpine
    Invoke-FixtureDocker run -d --name $redisName --label $ownerLabel -p "127.0.0.1:$($redisPort):6379" redis:7
    exit 0
}
if ($Action -eq 'stop') {
    foreach ($name in @($pgName,$redisName)) {
        $id = Invoke-FixtureDocker ps -aq --no-trunc --filter "name=^/$name$" --filter "label=$ownerLabel"
        if ($id -and $id -match '^[a-f0-9]{64}$') { Invoke-FixtureDocker rm -f -v $id }
    }
    exit 0
}
foreach ($key in [Environment]::GetEnvironmentVariables().Keys) {
    if ($key -match '^(TELEGRAM_|OPENAI_|DATABASE_URL$|DB_CONNECTION_STR$|REDIS_|PG[A-Z]|IB_TEST_|SQLITE_PATH$|AUTO_RECAP_|INSIGHTS_|BOT_TOKEN$|MTProto)') {
        [Environment]::SetEnvironmentVariable($key, $null, 'Process')
    }
}
$env:TELEGRAM_BOT_TOKEN = '100000:test-only'
$env:OPENAI_API_KEY = 'test-only'
$env:OPENAI_API_BASE = 'http://127.0.0.1:1'
$env:OPENAI_BASE_URL = 'http://127.0.0.1:1'
$env:REDIS_HOST = '127.0.0.1'
$env:REDIS_PORT = "$redisPort"
$env:IB_REQUIRE_SERVICES = '1'
$env:DATABASE_URL = 'postgres://postgres@127.0.0.1:1/disabled'
$env:DB_CONNECTION_STR = $env:DATABASE_URL
if ($Action -in @('test','go','inspect') -and $Probe -ne 'missing') {
    $pgId = Confirm-FixtureContainer $pgName $pgPort 5432
    $redisId = Confirm-FixtureContainer $redisName $redisPort 6379
    $env:IB_TEST_PG_PASSWORD = Invoke-FixtureDocker exec $pgId printenv POSTGRES_PASSWORD
    if ($env:IB_TEST_PG_PASSWORD -notmatch '^[A-F0-9]{48}$') { throw 'Unexpected fixture secret format' }
    $env:IB_TEST_PG_PORT = "$pgPort"
    $env:IB_TEST_REDIS_PORT = "$redisPort"
    if ($Probe -eq 'bad-password') { $env:IB_TEST_PG_PASSWORD = 'deliberately-incorrect' }
    if ($Probe -eq 'unreachable') {
        $env:IB_TEST_REDIS_PORT = '1'
        $env:IB_TEST_PG_PORT = '1'
    }
    $env:DATABASE_URL = "postgres://postgres:$($env:IB_TEST_PG_PASSWORD)@127.0.0.1:$($env:IB_TEST_PG_PORT)/postgres?sslmode=disable"
    $env:DB_CONNECTION_STR = $env:DATABASE_URL
    if ($Action -eq 'test' -and $GoDir) {
        $source = (Resolve-Path -LiteralPath $GoDir).Path
        $temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
        if (!$source.StartsWith((Join-Path $temp 'ib-port-'), [StringComparison]::OrdinalIgnoreCase)) {
            throw 'Use a disposable Go archive for the MTProto peer'
        }
        $env:IB_TEST_MTP_ARCHIVE = $source
    }
    if ($Action -eq 'inspect') {
        Invoke-FixtureDocker exec $pgId pg_isready -U postgres
        Invoke-FixtureDocker exec $redisId redis-cli ping
        exit 0
    }
}
switch ($Action) {
    'go' {
        $env:GOMAXPROCS = '2'
        $source = (Resolve-Path -LiteralPath $GoDir).Path
        $temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
        if (!$source.StartsWith((Join-Path $temp 'ib-port-'),[StringComparison]::OrdinalIgnoreCase) -or !$GoPackage -or !$GoTest) { throw 'Use the temporary Go archive and an explicit test selection' }
        Set-Location -LiteralPath $source
        & go test -mod=readonly -count=1 -run $GoTest $GoPackage
    }
    'fmt' { & cargo fmt --check }
    'clippy' { & cargo clippy --locked --all-targets --all-features -- -D warnings }
    'build' { & cargo build --locked @CargoArgs }
    'check' { & cargo check --locked @CargoArgs }
    'test' { & cargo test --locked --no-fail-fast @CargoArgs }
}
$code = $LASTEXITCODE
exit $code
