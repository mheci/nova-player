# Parallel work with git worktrees

Every parallel coding agent works in its own git worktree. Nobody edits the
main checkout while another agent is running there; worktrees prevent two
agents from overwriting each other and make reviews/merges explicit.

## Create a worktree

```powershell
pwsh -File tools/worktree.ps1 -Name feat-mpv-scripts
# WORKTREE=C:\Users\ash\Vibes\nova-worktrees\feat-mpv-scripts
# BRANCH=agent/feat-mpv-scripts
```

Rules:

1. Work only in the printed worktree path. Use it as the working directory for
   every read, edit, shell and build command.
2. Keep each task on its `agent/<name>` branch. Do not push directly to `main`.
3. Run `cargo check`, `cargo test`, and `cargo clippy` inside the worktree.
4. Commit there with a focused message; report the branch, commit hash and test
   results.
5. The integration owner reviews/merges each branch into `main` sequentially,
   resolving conflicts and re-running the full suite.
6. Never use multiple agents in the same worktree. One worktree = one owner.
7. GUI/desktop tests remain serialized: exactly one agent may own the desktop
   at a time, regardless of worktrees.

## Merge outline

```powershell
git checkout main
git merge --no-ff agent/feat-mpv-scripts
cargo test
git push origin main
```

If a branch is stale, rebase it inside its own worktree (`git rebase main`) and
re-run tests before merging. Delete merged worktrees with
`git worktree remove <path>` and the branch with `git branch -d agent/<name>`.
