#!/usr/bin/env bash
# Deterministically build the synthetic fixture corpus: four bare git repos
# plus fixtures.manifest.json, under OUT (default $LANTERNFISH_DATA/fixtures or
# $HOME/lanternfish-data/fixtures).
#
#   fixtures/make_fixtures.sh [OUT]
#
# Repos are written with git plumbing (hash-object / update-index /
# write-tree / commit-tree) against a scratch index, so no worktree filters
# touch the bytes (CRLF survives), and symlink and gitlink entries can be
# written directly. Identity, dates and config are pinned, so every object id
# is identical on every run and machine.
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went

OUT="${1:-${LANTERNFISH_DATA:-$HOME/lanternfish-data}/fixtures}"
if [[ -n "${LANTERNFISH_GIT:-}" ]]; then
  GIT="$LANTERNFISH_GIT"
elif [[ -x /opt/homebrew/bin/git ]]; then
  GIT=/opt/homebrew/bin/git
else
  GIT=git
fi

export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null LC_ALL=C TZ=UTC
export GIT_AUTHOR_NAME="lanternfish fixtures" GIT_AUTHOR_EMAIL="fixtures@lanternfish.invalid"
export GIT_COMMITTER_NAME="lanternfish fixtures" GIT_COMMITTER_EMAIL="fixtures@lanternfish.invalid"
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES

mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd -P)"
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/lanternfish-fixtures.XXXXXX")"
trap 'rm -rf "$SCRATCH"' EXIT

REPOS=(alpha alpha-fork edge vendorer)
for r in "${REPOS[@]}"; do rm -rf "${OUT:?}/$r.git"; done
rm -f "$OUT/fixtures.manifest.json"

TICK=1700000000
g() {
  "$GIT" -c core.hooksPath=/dev/null -c commit.gpgsign=false -c tag.gpgsign=false \
    -c core.precomposeunicode=false -c core.autocrlf=false -c gc.auto=0 "$@"
}

# begin REPO [PARENT]: select REPO and load PARENT's tree (or nothing) into a
# fresh scratch index.
begin() {
  export GIT_DIR="$OUT/$1.git" GIT_INDEX_FILE="$SCRATCH/index-$1"
  rm -f "$GIT_INDEX_FILE"
  if [[ $# -ge 2 ]]; then g read-tree "$2"; else g read-tree --empty; fi
}
# put PATH [MODE] < content
put() {
  local oid
  oid="$(g hash-object -w --no-filters --stdin)"
  g update-index --add --cacheinfo "${2:-100644},$oid,$1"
}
# gitlink PATH COMMIT
gitlink() { g update-index --add --cacheinfo "160000,$2,$1"; }
# drop PATH
drop() { g update-index --force-remove "$1"; }
# commit REF MSG [PARENT]: commit the scratch index, point REF at it; the
# new commit id is left in $LAST.
LAST=
commit() {
  local tree c
  TICK=$((TICK + 60))
  export GIT_AUTHOR_DATE="@$TICK +0000" GIT_COMMITTER_DATE="@$TICK +0000"
  tree="$(g write-tree)"
  if [[ $# -ge 3 ]]; then
    c="$(g commit-tree "$tree" -p "$3" -m "$2")"
  else
    c="$(g commit-tree "$tree" -m "$2")"
  fi
  g update-ref "$1" "$c"
  LAST="$c"
}
init_repo() {
  g init -q --bare -b "$2" "$OUT/$1.git"
  rm -rf "$OUT/$1.git/hooks" "$OUT/$1.git/description" "$OUT/$1.git/info"
}

# ---------------------------------------------------------------------------
# (a) alpha: branches main, release-1.0, feature-x; tags v0.9 (lightweight)
#     and v1.0 (annotated). Most files are shared across all refs.
# ---------------------------------------------------------------------------
init_repo alpha main
begin alpha
put README.md <<'EOF'
# alpha

Alpha is a tiny service used as a lanternfish fixture.
Build codes look like ABC123 or XYZ9.
EOF
put src/main.go <<'EOF'
package main

import (
	"context"
	"fmt"
)

func main() {
	ctx := context.WithValue(context.Background(), "k", "v")
	if err := run(ctx); err != nil {
		fmt.Println("error:", err)
	}
}

func run(ctx context.Context) error {
	client := NewHttpClient("https://example.invalid")
	resp, err := client.Get(ctx, "/status")
	if err != nil {
		return err
	}
	fmt.Println(resp)
	return nil
}
EOF
put src/http_client.go <<'EOF'
package main

import "context"

// HttpClient is a minimal HTTPClient; see also httpclient in the docs.
type HttpClient struct {
	base string
}

// NewHttpClient builds a client. fooClient, FooClient and foo_client are
// the spellings used across the codebase.
func NewHttpClient(base string) *HttpClient {
	return &HttpClient{base: base}
}

func (c *HttpClient) Get(ctx context.Context, path string) (string, error) {
	if ctx == nil {
		return "", nil
	}
	return c.base + path, nil
}
EOF
put src/lib.rs <<'EOF'
pub struct Foo {
    pub size: usize,
}

impl Foo {
    pub fn new() -> Self {
        Foo { size: 0 }
    }
}

pub fn THNN_CudaSpatialConvolution_updateOutput() -> Foo {
    let f = Foo::new();
    f
}
EOF
put config/app.yaml <<'EOF'
name: alpha
version: "0.9"
EOF
commit refs/heads/main "alpha: initial"
C1="$LAST"
g update-ref refs/tags/v0.9 "$C1"

begin alpha "$C1"
put src/main.go <<'EOF'
package main

import (
	"context"
	"fmt"
)

func main() {
	ctx := context.WithValue(context.Background(), "k", "v")
	if err := run(ctx); err != nil {
		fmt.Println("error:", err)
	}
}

func run(ctx context.Context) error {
	client := NewHttpClient("https://example.invalid")
	resp, err := client.Get(ctx, "/status")
	if err != nil {
		return err
	}
	fmt.Println(resp)
	return nil
}

func healthHandler(ctx context.Context) error {
	return run(ctx)
}
EOF
commit refs/heads/main "alpha: add healthHandler" "$C1"
C2="$LAST"

begin alpha "$C1"
put config/app.yaml <<'EOF'
name: alpha
version: "1.0"
EOF
commit refs/heads/release-1.0 "alpha: release 1.0" "$C1"
R1="$LAST"
TICK=$((TICK + 60))
GIT_COMMITTER_DATE="@$TICK +0000" g tag -a -m "alpha 1.0" v1.0 "$R1"

begin alpha "$C2"
put src/feature_x.go <<'EOF'
package main

import "context"

func featureXHandler(ctx context.Context) error {
	return run(ctx)
}
EOF
commit refs/heads/feature-x "alpha: feature x" "$C2"

# ---------------------------------------------------------------------------
# (b) alpha-fork: main, release-1.0 and v1.0 from alpha, then one diverged
#     file (src/http_client.go) on main.
# ---------------------------------------------------------------------------
init_repo alpha-fork main
GIT_DIR="$OUT/alpha-fork.git" g fetch -q --no-tags "$OUT/alpha.git" \
  "+refs/heads/main:refs/heads/main" \
  "+refs/heads/release-1.0:refs/heads/release-1.0" \
  "+refs/tags/v1.0:refs/tags/v1.0"
begin alpha-fork "$C2"
put src/http_client.go <<'EOF'
package main

import "context"

// HttpClient is a minimal HTTPClient; the fork adds retries.
type HttpClient struct {
	base    string
	retries int
}

func NewHttpClient(base string) *HttpClient {
	return &HttpClient{base: base, retries: 3}
}

func (c *HttpClient) Get(ctx context.Context, path string) (string, error) {
	if ctx == nil {
		return "", nil
	}
	return c.base + path, nil
}
EOF
commit refs/heads/main "fork: add retries" "$C2"

# ---------------------------------------------------------------------------
# (c) vendorer: default branch trunk; vendors alpha's src/http_client.go
#     byte-for-byte (same blob id) under vendor/.
# ---------------------------------------------------------------------------
init_repo vendorer trunk
ALPHA_HTTP="$(GIT_DIR="$OUT/alpha.git" g rev-parse "$C1:src/http_client.go")"
GIT_DIR="$OUT/alpha.git" g cat-file blob "$ALPHA_HTTP" >"$SCRATCH/http_client.go"
begin vendorer
put go.mod <<'EOF'
module example.invalid/vendorer

go 1.22
EOF
put cmd/app/main.go <<'EOF'
package main

import alpha "github.com/acme/alpha/src"

func main() {
	c := alpha.NewHttpClient("https://vendorer.invalid")
	_ = c
}
EOF
put vendor/github.com/acme/alpha/src/http_client.go <"$SCRATCH/http_client.go"
commit refs/heads/trunk "vendorer: initial"

# ---------------------------------------------------------------------------
# (d) edge: one branch (main) of edge cases for the skip rules and matching.
# ---------------------------------------------------------------------------
init_repo edge main
begin edge
printf 'line one\r\nif err != nil {\r\nCRLF_MARKER end\r\n' | put crlf.txt
{
  head -c 50000 /dev/zero | tr '\0' 'a'
  printf 'NEEDLE_IN_LONG_LINE'
  head -c 50000 /dev/zero | tr '\0' 'b'
  printf '\nshort second line\n'
} | put long_line.txt
{
  printf 'EXACT_MIB_MARKER\n'
  head -c $((1048576 - 17 - 1)) /dev/zero | tr '\0' 'x'
  printf '\n'
} | put exactly_1mib.txt
{
  printf 'TOO_LARGE_MARKER\n'
  head -c $((1048577 - 17 - 1)) /dev/zero | tr '\0' 'x'
  printf '\n'
} | put too_large.txt
printf 'BINARY_MARKER\n\0\1\2\3 binary tail BINARY_MARKER\n' | put binary.bin
{
  head -c 8192 /dev/zero | tr '\0' 'n'
  printf '\0LATE_NUL_MARKER\n'
} | put late_nul.txt
printf 'sign: \xe2\x84\xaaelvin\nlong s: \xc5\xbftop\nascii: kelvin stop\nupper: KELVIN STOP\ncaf\xc3\xa9 au lait\n' | put unicode.txt
printf 'version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345\n' | put assets/model.bin
printf 'crlf.txt' | put link_to_crlf 120000
printf 'SYMLINK_TARGET_MARKER.txt' | put dangling_link 120000
put empty.txt </dev/null
printf 'first line\nlast line NO_EOL_MARKER' | put no_trailing_newline.txt
printf '\n\n\n' | put only_newlines.txt
put punct.go <<'EOF'
if x != nil {
	return Vec::new()
}
let v = Foo::new(1);
w := y!= nil {
EOF
printf '#!/bin/sh\necho EXEC_MARKER\n' | put script.sh 100755
printf 'space in path SPACE_PATH_MARKER\n' | put 'dir with space/a b.txt'
printf 'NON_UTF8_PATH_MARKER\n' | put $'bad-\xff.txt'
gitlink vendor/submodule 1111111111111111111111111111111111111111
commit refs/heads/main "edge: cases"

unset GIT_DIR GIT_INDEX_FILE

# ---------------------------------------------------------------------------
# Manifest (mirror paths relative to this directory; refs sorted by name).
# ---------------------------------------------------------------------------
{
  printf '{\n  "format_version": 1,\n  "tier": "fixtures",\n  "repos": ['
  first_repo=1
  for r in "${REPOS[@]}"; do
    d="$OUT/$r.git"
    head_ref="$(GIT_DIR="$d" g symbolic-ref HEAD)"
    [[ $first_repo -eq 1 ]] || printf ','
    first_repo=0
    printf '\n    {\n      "repo_id": "fixtures/%s",\n      "host": "fixtures.invalid",\n' "$r"
    printf '      "clone_url": "https://fixtures.invalid/%s.git",\n      "mirror_path": "%s.git",\n' "$r" "$r"
    printf '      "hash_algo": "sha1",\n      "default_branch": "%s",\n      "refs": [' "$head_ref"
    first_ref=1
    while read -r ref; do
      commit_id="$(GIT_DIR="$d" g rev-parse "$ref^{commit}")"
      tree_id="$(GIT_DIR="$d" g rev-parse "$ref^{tree}")"
      [[ $first_ref -eq 1 ]] || printf ','
      first_ref=0
      printf '\n        {"name": "%s", "commit": "%s", "root_tree": "%s"}' "$ref" "$commit_id" "$tree_id"
    done < <(GIT_DIR="$d" g for-each-ref --sort=refname --format='%(refname)' refs/heads/ refs/tags/)
    printf '\n      ]\n    }'
  done
  printf '\n  ]\n}\n'
} >"$OUT/fixtures.manifest.json"

echo "fixtures written to $OUT"
