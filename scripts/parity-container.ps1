# Container acceptance test. The private network has no egress or published ports.
[CmdletBinding()]
param(
    [ValidatePattern('^ib-port-rust:[a-z0-9.-]+$')]
    [string] $Image = 'ib-port-rust:p11'
)
$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath (Split-Path -Parent $PSScriptRoot)
$prefix = 'ib-port-e2e-' + [guid]::NewGuid().ToString('N').Substring(0, 10)
$network = "$prefix-net"
$label = "ib.parity=$prefix"
$owned = [Collections.Generic.List[string]]::new()
$fixtures = (Resolve-Path -LiteralPath 'tests/support/container').Path

function Invoke-IsolatedDocker {
    & docker @args
    $code = $LASTEXITCODE
    if ($code -ne 0) { throw "Container check failed ($code)" }
}
function Assert-FixtureResult($Actual, $Expected, [string]$Stage) {
    if ($Actual -cne $Expected) { throw "Unexpected $Stage result. Expected $Expected, received $Actual" }
}
function Start-FixtureService([string]$Alias, [string[]]$Options) {
    $name = "$prefix-$Alias"
    $container = Invoke-IsolatedDocker run --detach --pull=never --name $name --label $label --network $network --network-alias $Alias @Options
    if ($container -notmatch '^[a-f0-9]{64}$') { throw "Missing container ID for $Alias" }
    $owned.Add($container)
    return $container
}
function Wait-FixtureReady([string]$Container) {
    $until = [datetime]::UtcNow.AddSeconds(100)
    do {
        $status = Invoke-IsolatedDocker inspect --format '{{.State.Status}} {{.State.Health.Status}}' $Container
        if ($status -eq 'running healthy') { return }
        if ($status -ne 'running starting') { throw "Unexpected service status $status" }
        Start-Sleep -Milliseconds 400
    } while ([datetime]::UtcNow -lt $until)
    throw 'Startup deadline exceeded'
}
function Invoke-FixtureSql([string]$Query) {
    Invoke-IsolatedDocker exec $pg psql -X -U postgres -d port_e2e -v ON_ERROR_STOP=1 -qAt -c $Query
}
function Invoke-FixtureRedis {
    Invoke-IsolatedDocker exec $cache redis-cli --raw @args
}
function Get-CapsuleMember([long]$ChatId) {
    $json = '{"payload":{"chat_id":' + $ChatId + '}}'
    [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($json))
}
function Stop-FixtureBot([string]$Container) {
    Invoke-IsolatedDocker stop --time 60 $Container | Out-Null
    Assert-FixtureResult (Invoke-IsolatedDocker inspect --format '{{.State.ExitCode}}' $Container) '0' 'graceful shutdown'
    Invoke-IsolatedDocker rm -v $Container | Out-Null
    [void]$owned.Remove($Container)
}

$config = Invoke-IsolatedDocker image inspect --format '{{json .Config}}' $Image | ConvertFrom-Json
Assert-FixtureResult (($config.ExposedPorts.psobject.Properties.Name | Sort-Object) -join ',') '7069/tcp,7071/tcp' 'exposed ports'
if (!$config.Healthcheck -or ($config.Env -match '^SQLITE_PATH=')) { throw 'Missing healthcheck or implicit SQLite' }
$imageId = Invoke-IsolatedDocker image inspect --format '{{.Id}}' $Image
$netId = Invoke-IsolatedDocker network create --internal --label $label $network
if ($netId -notmatch '^[a-f0-9]{64}$') { throw 'Missing private network ID' }

try {
    $env:POSTGRES_PASSWORD = [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(24))
    $env:DB_CONNECTION_STR = "postgres://postgres:$($env:POSTGRES_PASSWORD)@pg:5432/port_e2e?sslmode=disable"
    $env:DATABASE_URL = $env:DB_CONNECTION_STR
    $checks = @('--health-interval=1s','--health-timeout=3s','--health-retries=30')
    $pg = Start-FixtureService pg ($checks + @('--health-cmd=pg_isready -h 127.0.0.1 -U postgres -d port_e2e','-e','POSTGRES_PASSWORD','-e','POSTGRES_DB=port_e2e','postgres:16-alpine'))
    $cache = Start-FixtureService cache ($checks + @('--health-cmd=redis-cli ping','redis:7'))
    $fake = Start-FixtureService fake ($checks + @(
        '--health-cmd=wget -qO- http://127.0.0.1:8080/ready', '--mount', "type=bind,source=$fixtures,destination=/fixture,readonly",
        'python:3.13-alpine','python','-I','-B','/fixture/fake.py'
    ))
    foreach ($service in @($pg,$cache,$fake)) { Wait-FixtureReady $service }
    $botArgs = @(
        '-e','TELEGRAM_BOT_TOKEN=800001:fixture','-e','TELEGRAM_BOT_API_ENDPOINT=http://fake:8080',
        '-e','TELEGRAM_BOT_WEBHOOK_URL=http://bot:7071/hook','-e','OPENAI_API_HOST=http://fake:8080',
        '-e','OPENAI_API_SECRET=fixture','-e','OPENAI_API_MODEL_NAME=detail-model',
        '-e','SARCASTIC_CONDENSED_MODEL_NAME=condensed-model','-e','CHECK_MODEL=proof',
        '-e','RECAP_TRANSLATION_MODEL_NAME=linguist','-e','RECAP_FACT_CHECK_ENABLED=0',
        '-e','REDIS_HOST=cache','-e','REDIS_PORT=6379','-e','TIMEZONE_SHIFT_SECONDS=0'
    )
    $bot = Start-FixtureService bot ($botArgs + @('-e','DB_CONNECTION_STR','-e','IB_ALLOW_EMPTY_DATABASE=1',$imageId))
    Wait-FixtureReady $bot
    Invoke-IsolatedDocker exec $bot curl -fsS --max-time 4 -o /dev/null http://127.0.0.1:7069/health
    Invoke-IsolatedDocker exec $fake python -I -B /fixture/drive.py manual
    Stop-FixtureBot $bot
    Invoke-IsolatedDocker exec $fake python -I -B /fixture/drive.py manual-stop

    $histories = "SELECT count(*) FILTER (WHERE text LIKE '%LANTERN-NEW%'), count(*) FILTER (WHERE text LIKE '%LANTERN-OLD%' OR text LIKE '%UNAUTHORIZED%') FROM chat_histories"
    $logs = "SELECT count(*), count(*) FILTER (WHERE recap_inputs LIKE '%LANTERN-NEW%' AND recap_inputs NOT LIKE '%LANTERN-OLD%' AND recap_outputs LIKE '%LANTERN-NEW%') FROM log_chat_histories_recaps"
    Assert-FixtureResult (Invoke-FixtureSql $histories) '1|0' 'stored edit'
    Assert-FixtureResult (Invoke-FixtureSql $logs) '1|1' 'manual log'
    Assert-FixtureResult (Invoke-FixtureSql 'SELECT count(*) FROM recap_language_variants') '1' 'manual language set'
    Assert-FixtureResult (Invoke-FixtureSql 'SELECT count(*) FROM sent_messages') '0' 'no automatic deliveries yet'

    # Give a second enabled group a different original deadline. Starting
    # the production seeder should rescore both, including the overdue one.
    $group = -1000000007701L
    $second = -1000000007702L
    Invoke-FixtureSql "INSERT INTO telegram_chat_feature_flags (id,chat_id,chat_type,chat_title,feature_chat_histories_recap,feature_language,created_at,updated_at) SELECT gen_random_uuid(),$second,chat_type,'Fixture Second',true,'en',created_at,updated_at FROM telegram_chat_feature_flags WHERE chat_id=$group AND feature_chat_histories_recap"
    $queue = 'time_capsule/auto_recap_capsules'
    $a = Get-CapsuleMember $group
    $b = Get-CapsuleMember $second
    $now = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
    $past = $now - 30000
    $future = $now + 86400000
    Invoke-FixtureRedis ZADD $queue $past $a $future $b | Out-Null
    Assert-FixtureResult (Invoke-FixtureRedis ZSCORE $queue $a) "$past" 'overdue fixture'
    Assert-FixtureResult (Invoke-FixtureRedis ZSCORE $queue $b) "$future" 'future fixture'
    $bot = Start-FixtureService bot ($botArgs + @('-e','DATABASE_URL','-e','HEALTH_HTTP_PORT=7191',$imageId))
    Wait-FixtureReady $bot
    Invoke-IsolatedDocker exec $fake python -I -B /fixture/drive.py automatic
    Assert-FixtureResult (Invoke-FixtureRedis ZCARD $queue) '2' 'startup scheduler size'
    $score = [long](Invoke-FixtureRedis ZSCORE $queue $a)
    Assert-FixtureResult (Invoke-FixtureRedis ZSCORE $queue $b) "$score" 'both groups rescheduled'
    if ($score -le $now -or $score -ge $future) { throw 'Unchanged or invalid startup schedule' }
    Write-Output "PASS healthy at 7069 and 7191. Both startup scores moved from $past and $future to $score."
    # Advance the actual sorted-set member. Do not substitute a direct test
    # call for the production one-second poller.
    Invoke-FixtureRedis ZADD $queue $past $a | Out-Null
    Invoke-IsolatedDocker exec $fake python -I -B /fixture/drive.py delivered
    Stop-FixtureBot $bot
    $returned = Invoke-IsolatedDocker exec $fake python -I -B /fixture/drive.py scheduled-stop
    if ($returned -notmatch '^[1-9][0-9]*$') { throw 'Missing automatic message ID' }
    Assert-FixtureResult (Invoke-FixtureSql "SELECT message_id FROM sent_messages WHERE chat_id=$group") "$returned" 'actual delivery receipt'
    Assert-FixtureResult (Invoke-FixtureSql $logs) '2|2' 'manual and scheduled recap logs'
    Assert-FixtureResult (Invoke-FixtureSql 'SELECT count(*) FROM recap_language_variants') '2' 'both language sets'
    Assert-FixtureResult (Invoke-FixtureSql "SELECT count(*) FROM sent_messages WHERE chat_id=$group") '1' 'automatic send'
    Assert-FixtureResult (Invoke-FixtureRedis ZCARD $queue) '2' 'requeued groups'
    Assert-FixtureResult (Invoke-FixtureRedis ZSCORE $queue $a) "$score" 'rescheduled after delivery'
    Assert-FixtureResult (Invoke-FixtureRedis ZSCORE $queue $b) "$score" 'unaffected group'
    Assert-FixtureResult (Invoke-FixtureRedis PTTL $queue) '-1' 'queue lifetime'
    Write-Output 'PASS two correct recap logs, two variant sets, one scheduled sent-message row and two future capsules'
} finally {
    $cleanupFailed = $false
    # A failed start can leave a created container before run returns its ID.
    $created = @(Invoke-IsolatedDocker ps -aq --no-trunc --filter "label=$label" --filter "name=^/$prefix-")
    foreach ($id in $created) {
        if ($id -match '^[a-f0-9]{64}$' -and !$owned.Contains($id)) { $owned.Add($id) }
    }
    $owned.Reverse()
    foreach ($id in $owned) {
        $null = & docker rm -f -v $id
        $result = $LASTEXITCODE
        if ($result -ne 0) { $cleanupFailed = $true }
    }
    $null = & docker network rm $netId
    $result = $LASTEXITCODE
    $remaining = @(Invoke-IsolatedDocker ps -aq --filter "label=$label")
    $remaining += @(Invoke-IsolatedDocker network ls -q --filter "label=$label")
    if ($remaining.Count -or $result -ne 0 -or $cleanupFailed) { throw "Inspect remaining resources with label $label" }
    Write-Output 'PASS isolated container and network cleanup'
}
