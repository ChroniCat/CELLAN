# No remote access. Status includes untracked files even if status.showUntrackedFiles is off.
function Get-CellanCandidateState([string]$Repo) {
    $head = @(& git -C $Repo rev-parse --verify HEAD)
    if ($LASTEXITCODE -or $head.Count -ne 1 -or $head[0] -cnotmatch '^[0-9a-f]{40}$') {
        throw 'Cannot identify candidate HEAD'
    }
    $paths = @(& git -C $Repo status --porcelain=v1 --untracked-files=all)
    if ($LASTEXITCODE) { throw 'Cannot verify candidate working tree' }
    return [pscustomobject]@{
        commit=$head[0]; git_dirty=($paths.Count -ne 0); dirty_count=$paths.Count; dirty_entries=$paths
    }
}

function Assert-CellanCandidate([string]$Repo, [string]$Commit, [string]$Phase) {
    $state = Get-CellanCandidateState $Repo
    if ($state.commit -cne $Commit -or $state.git_dirty) {
        throw "Candidate changed at $Phase. A clean, committed worktree at $Commit is required."
    }
}
