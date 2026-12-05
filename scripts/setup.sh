#!/usr/bin/env bash
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"
previous_hooks=$(git rev-parse --path-format=absolute --git-path hooks)
hooks="$(git rev-parse --path-format=absolute --git-common-dir)/local-prepush-hooks"
mkdir -p "$hooks"

# Keep the clone's previous hooks, including user-level hooks, in every worktree.
if [[ $previous_hooks != "$hooks" ]]; then
    ln -sfn "$previous_hooks" "$hooks/.previous"
fi
for hook in "$hooks/.previous/"*; do
    [[ -f $hook && ${hook##*/} != pre-push ]] || continue
    ln -sfn "$hook" "$hooks/${hook##*/}"
done

install -m 755 scripts/prepush.sh "$hooks/pre-push"
git config --local core.hooksPath "$hooks"
printf 'Installed pre-push checks in %s\n' "$hooks"
