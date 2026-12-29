# Lios

Read `~/private/lios/HANDOFF.md` before doing anything: state, open items, owner rules, how to build.
This repo is public: never commit that file or anything private from it.

## Agent workflow

This applies to every change, without being asked. It overrides any personal rule that makes
delegating to a coder opt-in. If your task starts "You are the coder." or "You are the reviewer.",
do only that job: never delegate, push or merge.

| Role | Runs on |
|---|---|
| Lead: orchestration, architecture, design, merging | Claude Sonnet, latest version |
| Coder: all code and tests | Pi, `litellm/deepseek-cheap`, thinking `high` |
| Reviewer: every pull request | Codex, `gpt-6.3-astra`, reasoning `high` |

The lead plans and checks, but does not write the code. Docs and agent config it may edit itself.

### Steps

1. **Plan** on a feature branch from current `origin/main`, never on `main` itself. Commit what the
   coder needs to see.
2. **Code:** `delegate_task` to provider `pi` with `isolation: "worktree"`. The brief starts "You are
   the coder." and gives goal, files, constraints, the checks below, and asks for a commit. Bring
   that commit onto the feature branch.
3. **Check** yourself: read the whole diff and run the checks.
4. **Open a PR** against `main`.
5. **Review:** `delegate_task` to provider `codex`. The brief starts "You are the reviewer." and
   gives the PR, its head SHA and the goal. It changes no files and ends with `APPROVE <sha>` or
   `CHANGES REQUESTED` with findings.
6. **Fix** findings through the coder (after two rounds, the lead fixes them itself). Every new
   commit needs a new Codex review.
7. **Merge** without asking the owner, when Codex approved the current head SHA, the checks pass on
   it and the PR is mergeable. Use a merge commit and pin the head
   (`gh pr merge <n> --merge --match-head-commit <sha>`).

If Pi or Codex is unavailable, stop and say so. Do not swap in another model, and never merge
without the Codex approval. Outside T3 Code, use `pi -p --model litellm/deepseek-cheap --thinking
high` and `codex exec -m gpt-6.3-astra -c model_reasoning_effort=high` with the same briefs.

Merging is not deploying. Deploys stay with ops.

### Checks

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
python3 -B -m unittest discover -s scripts
```

For changes under `app/`, also build the iOS app (how: see the private handoff).
