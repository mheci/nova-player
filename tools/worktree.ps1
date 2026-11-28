param(
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^[a-z0-9][a-z0-9-]*$')]
    [string]$Name,

    [string]$Base = 'main'
)

$ErrorActionPreference = 'Stop'

$root = Split-Path -Parent (Split-Path -Parent $PSCommandPath)
$worktreeRoot = Join-Path (Split-Path -Parent $root) 'nova-worktrees'
$path = Join-Path $worktreeRoot $Name
$branch = "agent/$Name"

if (-not (Test-Path -LiteralPath $worktreeRoot)) {
    New-Item -ItemType Directory -Path $worktreeRoot | Out-Null
}

if (Test-Path -LiteralPath $path) {
    throw "Worktree path already exists: $path"
}

Push-Location $root
try {
    $existing = & git branch --list $branch
    if ($existing) {
        throw "Branch already exists: $branch"
    }
    & git worktree add -b $branch $path $Base
    if ($LASTEXITCODE -ne 0) { throw "git worktree add failed" }
}
finally {
    Pop-Location
}

Write-Output "WORKTREE=$path"
Write-Output "BRANCH=$branch"
Write-Output "All edits, builds and commits for this task must happen in that directory."
