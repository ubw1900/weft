#!/usr/bin/env bash
# Resolve the official range without changing HEAD, the index, or Zed's FETCH_HEAD.
set -euo pipefail

die() { printf 'GPUI: %s\n' "$*" >&2; exit 1; }
url=https://github.com/zed-industries/gpui
remote=$url
if configured=$(git remote get-url gpui-upstream 2>/dev/null); then
    [[ ${configured%.git} == "$url" ]] || die '请核对 gpui-upstream 的地址'
    remote=gpui-upstream
fi

snapshot=$(git log -1 --format=%H --grep='^git-subtree-dir: gpui/*$' HEAD)
[[ -n $snapshot ]] || die '找不到 GPUI 子树历史，请检查是否为浅克隆'
base=$(git show -s --format='%(trailers:key=git-subtree-split,valueonly)' "$snapshot")
[[ $base =~ ^[0-9a-f]{40}$ ]] || die '无效的 git-subtree-split'

fetch_commit() {
    if ! git cat-file -e "$1^{commit}" 2>/dev/null; then
        git fetch --no-tags --no-write-fetch-head "$remote" "$1"
    fi
    git cat-file -e "$1^{commit}"
}

if [[ $# == 1 && $1 == main ]]; then
    git fetch --no-tags --no-write-fetch-head "$remote" refs/heads/main:refs/remotes/gpui-upstream/main
    target=$(git rev-parse --verify 'refs/remotes/gpui-upstream/main^{commit}')
elif [[ $# == 2 && $1 == release && $2 =~ ^[0-9a-f]{40}$ ]]; then
    manifest=$(git show "$2:Cargo.toml")
    target=
    revision='(^|[,{[:space:]])rev[[:space:]]*=[[:space:]]*"([0-9a-f]{40})"'
    while IFS= read -r line; do
        [[ $line != *"\"$url\""* || $line =~ ^[[:space:]]*# ]] && continue
        [[ $line =~ $revision ]] || die "无法解析正式版 GPUI 依赖：$line"
        pin=${BASH_REMATCH[2]}
        [[ -z $target || $target == "$pin" ]] || die '正式版引用了多个 GPUI rev'
        target=$pin
    done <<< "$manifest"
    [[ -n $target ]] || die '正式版未固定官方 GPUI rev'
    fetch_commit "$target"
else
    die '用法：bash script/gpui-upstream.sh main | release <Zed 正式版完整提交哈希>'
fi

# A fresh clone contains the squash snapshot, not necessarily its upstream object.
fetch_commit "$base"
snapshot_tree=$(git rev-parse "$snapshot^{tree}")
base_tree=$(git rev-parse "$base^{tree}")
[[ $snapshot_tree == "$base_tree" ]] || die '子树快照与上游基点不一致'
printf 'base=%s\ntarget=%s\n' "$base" "$target"
if [[ $base == "$target" ]]; then
    echo 'GPUI 已同步，无需合并。'
elif git merge-base --is-ancestor "$base" "$target"; then
    git diff --shortstat "$base" "$target"
    printf '审查差异并确认自动提交后可执行：git subtree merge --prefix=gpui --squash %s\n' "$target"
else
    die '目标不是当前基点的后继，禁止自动回退或跨分叉合并'
fi
