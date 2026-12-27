# Export only the source tree used for Go comparison fixtures. Never run Go in the checkout.
$ErrorActionPreference = 'Stop'
$revision = '91184ab4773e1590b38fc306e952f373da90c6eb'
$go = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..\insights-bot-go')).Path
$paths = @('go.mod','go.sum','internal','ent','pkg','locales','cmd')
$files = & git -C $go ls-tree -r --name-only $revision -- @paths
$code = $LASTEXITCODE
if ($code -ne 0 -or !$files) { throw 'Cannot read pinned Go tree' }
foreach ($file in $files) {
    # internal/models/logs/logs.go is the tracked Go model, not runtime output.
    if ($file -notmatch '^(go\.(mod|sum)|(internal|ent|pkg|locales|cmd)/[a-zA-Z0-9_./-]+\.(go|yaml))$' -or $file -match '(^|/)(\.{1,2}|\.env[^/]*)(/|$)') {
        throw 'Unexpected entry in fixture archive'
    }
}
$folder = New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) ('ib-port-go-' + [guid]::NewGuid().ToString('N')))
$archive = Join-Path $folder.FullName 'source.tar'
& git -C $go archive --format=tar --output=$archive $revision -- @paths
$code = $LASTEXITCODE
if ($code -ne 0) { throw 'Export failed' }
& tar -xf $archive -C $folder.FullName
$code = $LASTEXITCODE
if ($code -ne 0) { throw 'Extract failed' }
Remove-Item -LiteralPath $archive
Write-Output $folder.FullName
