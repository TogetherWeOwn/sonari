#!/usr/bin/env bash
set -euo pipefail

fail() {
    printf 'pre-push: %s\n' "$*" >&2
    exit 1
}

require() {
    command -v "$1" >/dev/null || fail "Install $1 before pushing."
}

root=$(git rev-parse --show-toplevel)
cd "$root"
git_dir=$(git rev-parse --absolute-git-dir)
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT

check_commit() {
    local tip=$1 scan_base=$2 scope_base=$3
    local range=$tip path lock_digest
    local log_options=(--format=medium --no-color --no-notes --no-show-signature
        --no-ext-diff --no-textconv --text --root --diff-merges=first-parent
        --no-renames --src-prefix=a/ --dst-prefix=b/)
    local rust=false core=false deploy=false tooling=false

    printf 'pre-push: checking %s\n' "$tip"
    require gitleaks
    if [[ -n $scan_base ]] && git cat-file -e "$scan_base^{commit}" 2>/dev/null; then
        range="$scan_base..$tip"
    fi
    # Gitleaks can return success when its Git subprocess fails. Verify the
    # same patch command first, and force a format independent of user config.
    GIT_DIR="$git_dir" git -C "$git_dir" log -p -U0 "${log_options[@]}" "$range" -- >/dev/null
    printf '[extend]\nuseDefault = true\n' > "$tmp/gitleaks.toml"
    # Gitleaks also reads .gitleaksignore from its source directory.
    GIT_DIR="$git_dir" gitleaks git --no-banner --redact=100 --config "$tmp/gitleaks.toml" \
        --gitleaks-ignore-path "$tmp" --ignore-gitleaks-allow \
        --log-opts="${log_options[*]} $range --" "$git_dir"

    scope_base=$(git merge-base "$tip" "$scope_base" 2>/dev/null || git hash-object -t tree /dev/null)
    git diff --no-ext-diff --no-renames --name-only -z "$scope_base" "$tip" > "$tmp/paths"
    while IFS= read -r -d '' path; do
        case "$path" in
            AGENTS.md|docs/*) ;;
            scripts/setup.sh|scripts/prepush.sh) tooling=true ;;
            .github/scripts/*|scripts/cost-readback.py) deploy=true ;;
            .github/workflows/*) deploy=true; rust=true; core=true ;;
            workers/api/wrangler.toml) deploy=true; rust=true ;;
            workers/api/*) rust=true ;;
            *) rust=true; core=true ;;
        esac
    done < "$tmp/paths"

    if [[ $rust == false && $deploy == false && $tooling == false ]]; then
        printf 'pre-push: no code or build inputs changed\n'
        return
    fi

    # Materialize the committed tree with a separate index. Ignored files,
    # unstaged edits and a different checked-out branch cannot affect the checks.
    mkdir -p "$tmp/tree"
    GIT_INDEX_FILE="$tmp/index" git read-tree "$tip"
    GIT_INDEX_FILE="$tmp/index" git --work-tree="$tmp/tree" checkout-index --all --prefix="$tmp/tree/"
    (
        cd "$tmp/tree"
        unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR GIT_PREFIX
        if [[ $tooling == true ]]; then
            [[ ! -f scripts/setup.sh ]] || bash -n scripts/setup.sh
            [[ ! -f scripts/prepush.sh ]] || bash -n scripts/prepush.sh
        fi
        if [[ $deploy == true ]]; then
            require python3
            require node
            python3 -m unittest discover -s .github/scripts/tests
            node --test .github/scripts/tests/test_job_contract_receiver.mjs
        fi
        if [[ $rust == true ]]; then
            require cargo
            require worker-build
            require node
            require python3
            [[ $(worker-build --version) == 0.9.0 ]] || fail 'Install worker-build 0.9.0 (the CI version).'

            export CARGO_TARGET_DIR="$root/target/prepush"
            python3 .github/scripts/pqc_check.py static
            cargo +stable fmt --all --check
            cargo +stable clippy --workspace --all-targets --locked -- -D warnings
            cargo +stable clippy --workspace --target wasm32-unknown-unknown --locked -- -D warnings
            if [[ $core == true ]]; then
                cargo +stable test -p catalog-core --locked
            fi
            cargo +stable test -p catalog-api-worker --locked

            # worker-build compiles release Wasm and creates the same package as CI.
            lock_digest=$(git hash-object Cargo.lock)
            (cd workers/api && RUSTUP_TOOLCHAIN=stable worker-build --release)
            [[ $(git hash-object Cargo.lock) == "$lock_digest" ]] || fail 'Worker build changed Cargo.lock.'

            cd workers/api/build
            [[ -s index.js && -s index_bg.wasm ]] || fail 'Worker package is missing JS or Wasm.'
            node --input-type=module --check < index.js
            local wasm_bytes compressed_bytes
            wasm_bytes=$(wc -c < index_bg.wasm)
            # Wrangler reports gzip size over the combined module contents.
            compressed_bytes=$(node -e '
                const { readFileSync } = require("node:fs");
                const { gzipSync } = require("node:zlib");
                const wasm = readFileSync("index_bg.wasm");
                if (!wasm.subarray(0, 8).equals(Buffer.from("0061736d01000000", "hex"))) {
                    console.error("pre-push: Invalid Worker Wasm header.");
                    process.exit(1);
                }
                console.log(gzipSync(Buffer.concat([wasm, readFileSync("index.js")])).length);
            ')
            printf 'pre-push: Worker Wasm %s bytes, gzip package %s bytes\n' "$wasm_bytes" "$compressed_bytes"
            (( compressed_bytes <= 10 * 1024 * 1024 )) || fail 'Worker package exceeds the 10 MiB compressed Workers Paid limit.'
        fi
    )
    rm -rf -- "$tmp/tree"
}

if [[ ${0##*/} == pre-push ]]; then
    [[ $# == 2 ]] || fail 'Expected Git pre-push arguments.'
    cat > "$tmp/refs"
    remote_main=
    looked_up_main=false
    while read -r -u 3 local_ref local_oid _remote_ref remote_oid; do
        [[ $local_oid =~ ^0+$ ]] && continue  # Ref deletion has no outgoing commits.
        tip=$(git rev-parse --verify "$local_oid^{commit}") || fail "Cannot check $local_ref as a commit."
        if [[ $remote_oid =~ ^0+$ ]]; then
            # An unborn remote ref has no old tip. Use the actual push target's
            # main ref as the scan boundary, or scan the full history if absent.
            if [[ $looked_up_main == false ]]; then
                remote_main=$(git ls-remote --refs -- "$2" refs/heads/main)
                remote_main=${remote_main%%$'\t'*}
                looked_up_main=true
            fi
            remote_oid=$remote_main
        fi
        check_commit "$tip" "$remote_oid" "refs/remotes/$1/main"
    done 3< "$tmp/refs"

    previous="$(dirname "$0")/.previous/pre-push"
    if [[ -x $previous ]]; then
        "$previous" "$@" < "$tmp/refs"
    fi
else
    [[ $# -le 1 ]] || fail 'Usage: scripts/prepush.sh [base-ref]'
    base=$(git rev-parse --verify --end-of-options "${1:-origin/main}^{commit}") || fail 'Fetch origin/main or supply a base ref.'
    check_commit "$(git rev-parse HEAD)" "$base" "$base"
fi

printf 'pre-push: passed\n'
