#!/usr/bin/env bash
# Tests for lib.sh, prepare.sh and upload.sh. Needs only bash, jq and
# coreutils. A stand-in gh on PATH answers every GitHub call; the real gh is
# never run.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
FIXTURES="$HERE/fixtures"
TMPDIR="$(mktemp -d)"
export TMPDIR
trap 'rm -rf "$TMPDIR"' EXIT
# shellcheck source=lib.sh
. "$HERE/lib.sh"

test_valid_tag_accepts_release_tags() { valid_tag v0.0.1-alpha && valid_tag v1.2.3 && valid_tag v0.0.2-beta.1; }
test_valid_tag_rejects_shell_text()  { ! valid_tag main && ! valid_tag 'v0.0.1-alpha;rm' && ! valid_tag 'v0.0.1 alpha' && ! valid_tag 0.0.1; }
test_parse_store_format_reads_14()   { f=$(mktemp); printf 'x\npub const STORE_FORMAT_VERSION: u32 = 14;\n' >"$f"; [ "$(parse_store_format "$f")" = 14 ]; }
test_parse_store_format_fails_on_none_or_two() { f=$(mktemp); printf 'none\n' >"$f"; ! parse_store_format "$f" 2>/dev/null || return 1
  printf 'pub const STORE_FORMAT_VERSION: u32 = 1;\npub const STORE_FORMAT_VERSION: u32 = 2;\n' >"$f"; ! parse_store_format "$f" 2>/dev/null; }
test_read_min_pickaxe() { d=$(mktemp -d)
  [ "$(read_min_pickaxe "$d/missing")" = null ] || return 1
  echo none >"$d/f"; [ "$(read_min_pickaxe "$d/f")" = null ] || return 1
  echo 0.0.9 >"$d/f"; [ "$(read_min_pickaxe "$d/f")" = '"0.0.9"' ] || return 1
  echo v0.0.9 >"$d/f"; ! read_min_pickaxe "$d/f" 2>/dev/null; }
test_release_json_exact() { [ "$(release_json v0.0.1-alpha 14 null)" = '{"tag":"v0.0.1-alpha","store_format":14,"min_pickaxe":null}' ] &&
  [ "$(release_json v0.0.2-alpha 15 '"0.0.9"')" = '{"tag":"v0.0.2-alpha","store_format":15,"min_pickaxe":"0.0.9"}' ]; }
test_decide_signs_complete_release()  { [ "$(decide push v0.0.1-alpha abc abc yes yes yes)" = sign ]; }
test_decide_dispatch_signs()          { [ "$(decide workflow_dispatch v0.0.1-alpha abc abc yes yes yes)" = sign ]; }
test_decide_skips_pull_request_runs() { [ "$(decide pull_request feat/x abc abc yes yes yes)" = "skip not a tag push" ]; }
test_decide_skips_when_tag_moved()    { [ "$(decide push v0.0.1-alpha abc def yes yes yes)" = "skip tag moved" ]; }
test_decide_refuses_off_main()        { [ "$(decide push v0.0.1-alpha abc abc no yes yes)" = "refuse not on main" ]; }
test_decide_waits_for_windows()       { [ "$(decide push v0.0.1-alpha abc abc yes yes no)" = "wait Release Windows" ]; }
test_decide_waits_for_release()       { [ "$(decide push v0.0.1-alpha abc abc yes no yes)" = "wait Release" ]; }
test_decide_refuses_bad_tag()         { [ "$(decide push 'v0.0.1-alpha;rm' abc abc yes yes yes)" = "refuse bad tag" ] &&
  [ "$(decide workflow_dispatch main abc abc yes yes yes)" = "refuse bad tag" ]; }

mkrel() { d=$(mktemp -d); for n in p2poolv2_node-x86_64-unknown-linux-gnu.tar.xz source.tar.gz; do
  echo "$n" >"$d/$n"; sha256sum "$d/$n" | awk -v n="$n" '{print $1"  "n}' >"$d/$n.sha256"; done
  echo cfg >"$d/config.sample.toml"; echo '{}' >"$d/release.json"; echo old >"$d/sha256.sum"; echo "$d"; }
test_expected_assets_from_manifest() { e=$(expected_assets "$FIXTURES/dist-manifest.json")
  echo "$e" | grep -qx p2poolv2_node-x86_64-pc-windows-msvc.zip && echo "$e" | grep -qx p2poolv2_node-installer.sh &&
  ! echo "$e" | grep -q '\.sha256$' && ! echo "$e" | grep -qx sha256.sum && [ "$(echo "$e" | wc -l)" -eq 8 ]; }
test_missing_assets_lists_windows_zip() { d=$(mktemp -d); for n in $(expected_assets "$FIXTURES/dist-manifest.json"); do touch "$d/$n"; done
  rm "$d/p2poolv2_node-x86_64-pc-windows-msvc.zip"; [ "$(missing_assets "$FIXTURES/dist-manifest.json" "$d")" = p2poolv2_node-x86_64-pc-windows-msvc.zip ]; }
test_missing_assets_without_manifest() { d=$(mktemp -d); [ "$(missing_assets "$d/dist-manifest.json" "$d")" = dist-manifest.json ]; }
test_build_sums_format_and_order() { d=$(mkrel); s=$(build_sums "$d") || return 1
  [ "$(echo "$s" | awk '{print $2}' | tr '\n' ' ')" = "config.sample.toml p2poolv2_node-x86_64-unknown-linux-gnu.tar.xz release.json source.tar.gz " ] &&
  echo "$s" | grep -qE '^[0-9a-f]{64}  source\.tar\.gz$'; }
test_build_sums_refuses_mismatch() { d=$(mkrel); echo tampered >"$d/source.tar.gz"; ! build_sums "$d" 2>/dev/null; }
test_build_sums_refuses_malformed_sha256() { d=$(mkrel); echo 0123456789 >"$d/source.tar.gz.sha256"; ! build_sums "$d" 2>/dev/null || return 1
  : >"$d/source.tar.gz.sha256"; ! build_sums "$d" 2>/dev/null; }
test_build_sums_accepts_uppercase_sha256() { d=$(mkrel); h=$(sha256sum "$d/source.tar.gz" | cut -c1-64)
  echo "${h^^}  source.tar.gz" >"$d/source.tar.gz.sha256"; s=$(build_sums "$d") || return 1
  echo "$s" | grep -qx "$h  source.tar.gz"; }
test_build_sums_refuses_failed_hash() { d=$(mkrel)
  # config.sample.toml has no .sha256 file, so only the hash check can catch this.
  ( sha256sum() { case "$1" in */config.sample.toml) return 1 ;; *) command sha256sum "$@" ;; esac; }
    ! build_sums "$d" 2>"$TMPDIR/sums.err" ) && grep -q 'config.sample.toml' "$TMPDIR/sums.err"; }
test_already_signed_when_sums_and_json_match() { n=$(mktemp -d); p=$(mktemp -d); echo s >"$n/SHA256SUMS.txt"; echo j >"$n/release.json"
  cp "$n"/* "$p"/; echo b >"$p/SHA256SUMS.txt.sigstore.json"; already_signed "$n" "$p" || return 1
  echo j2 >"$n/release.json"; ! already_signed "$n" "$p"; }
test_not_signed_without_bundle() { n=$(mktemp -d); p=$(mktemp -d); echo s | tee "$n/SHA256SUMS.txt" >"$p/SHA256SUMS.txt"
  echo j | tee "$n/release.json" >"$p/release.json"; ! already_signed "$n" "$p"; }

# The fixtures release.json and runs-*.json are the real v0.0.1-alpha release
# and its two push runs, trimmed to the fields the checks read.
REAL_SHA=74b5a5da4b1ba6f7e6e6747f4fdb2d699420d254
ZIP=p2poolv2_node-x86_64-pc-windows-msvc.zip
fx_run() { newest_tag_run v0.0.1-alpha "$REAL_SHA" <"$FIXTURES/runs-$1.json"; }
test_newest_tag_run_picks_the_tag_run() { [ "$(fx_run release | jq -r .id)" = 50024664681 ] && [ "$(fx_run windows | jq -r .id)" = 50024664387 ]; }
test_newest_tag_run_picks_newest() { r=$(jq '.workflow_runs += [.workflow_runs[0] | .id = 2 | .created_at = "2026-12-17T11:00:00Z"]' \
  "$FIXTURES/runs-release.json" | newest_tag_run v0.0.1-alpha "$REAL_SHA") || return 1; [ "$(jq -r .id <<<"$r")" = 2 ]; }
test_newest_tag_run_ignores_other_runs() { for e in '.head_branch = "main"' ".head_sha = \"$SHA_B\"" '.event = "pull_request"' '.conclusion = "failure"'; do
  r=$(jq ".workflow_runs[0] |= ($e)" "$FIXTURES/runs-release.json" | newest_tag_run v0.0.1-alpha "$REAL_SHA") || return 1
  [ -z "$r" ] || return 1; done; }
test_newest_tag_run_fails_on_bad_answer() { ! echo '<html>' | newest_tag_run v0.0.1-alpha "$REAL_SHA" 2>/dev/null &&
  ! echo '{"message":"Not Found"}' | newest_tag_run v0.0.1-alpha "$REAL_SHA" 2>/dev/null &&
  ! printf '' | newest_tag_run v0.0.1-alpha "$REAL_SHA" 2>/dev/null; }
# ci_check [RELEASE_EDIT] [RELEASE_RUN_EDIT] [WINDOWS_RUN_EDIT]: assets_built_by_ci
# on the fixtures after the given jq edits.
ci_check() { local d; d=$(mktemp -d); jq "${1:-.}" "$FIXTURES/release.json" >"$d/rel" &&
  fx_run release | jq "${2:-.}" >"$d/run" && fx_run windows | jq "${3:-.}" >"$d/win" &&
  assets_built_by_ci "$d/rel" "$d/run" "$d/win"; }
at() { echo "(.assets[] | select(.name == \"$1\") | .updated_at) = \"$2\""; }
test_assets_built_by_ci_accepts_real_release() { ci_check; }
test_assets_built_by_ci_ignores_signed_set() { ci_check '.assets += [{name: "release.json"},
  {name: "SHA256SUMS.txt", uploader: {login: "someone", id: 1}, updated_at: "2027-01-01T00:00:00Z"}, {name: "SHA256SUMS.txt.sigstore.json"}]'; }
test_assets_built_by_ci_refuses_other_uploader() {
  ! ci_check '(.assets[] | select(.name == "source.tar.gz") | .uploader) = {login: "someone", id: 1}' 2>"$TMPDIR/ci.err" &&
  grep -q 'source.tar.gz' "$TMPDIR/ci.err"; }
test_assets_built_by_ci_refuses_asset_without_uploader() { ! ci_check 'del(.assets[0].uploader)' 2>/dev/null; }
test_assets_built_by_ci_run_end_boundary() { ci_check "$(at source.tar.gz 2026-12-17T10:20:30Z)" || return 1
  ! ci_check "$(at source.tar.gz 2026-12-17T10:20:31Z)" 2>"$TMPDIR/ci.err" && grep -q 'source.tar.gz' "$TMPDIR/ci.err"; }
test_assets_built_by_ci_run_start_boundary() { ci_check "$(at config.sample.toml 2026-12-17T09:49:56Z)" || return 1
  ! ci_check "$(at config.sample.toml 2026-12-17T09:49:55Z)" 2>/dev/null; }
test_assets_built_by_ci_windows_zip_uses_windows_run() {
  # Release Windows ended 10:16:24Z, Release ended 10:20:30Z.
  ci_check "$(at "$ZIP" 2026-12-17T10:16:24Z)" || return 1
  ! ci_check "$(at "$ZIP" 2026-12-17T10:16:25Z)" 2>/dev/null || return 1
  ! ci_check "$(at "$ZIP.sha256" 2026-12-17T10:16:25Z)" 2>/dev/null || return 1
  ci_check "$(at "$ZIP" 2026-12-17T10:25:00Z)" . '.updated_at = "2026-12-17T10:30:00Z"' || return 1
  ! ci_check "$(at source.tar.gz 2026-12-17T10:25:00Z)" . '.updated_at = "2026-12-17T10:30:00Z"' 2>/dev/null; }
test_assets_built_by_ci_refuses_without_run() { d=$(mktemp -d); : >"$d/none"; fx_run release >"$d/run"
  ! assets_built_by_ci "$FIXTURES/release.json" "$d/run" "$d/none" 2>/dev/null &&
  ! assets_built_by_ci "$FIXTURES/release.json" "$d/none" "$d/run" 2>/dev/null; }
test_assets_built_by_ci_fails_on_bad_release() { d=$(mktemp -d); echo '<html>' >"$d/rel"; fx_run release >"$d/run"
  ! assets_built_by_ci "$d/rel" "$d/run" "$d/run" 2>/dev/null && echo '{}' >"$d/rel" && ! assets_built_by_ci "$d/rel" "$d/run" "$d/run" 2>/dev/null; }
test_unlisted_assets_names_unlisted_download() { d=$(mktemp -d); touch "$d/source.tar.gz" "$d/extra.bin"
  [ "$(unlisted_assets "$FIXTURES/release.json" "$d")" = extra.bin ]; }
test_unlisted_assets_empty_when_all_listed() { d=$(mktemp -d); touch "$d/source.tar.gz" "$d/sha256.sum" "$d/$ZIP"
  u=$(unlisted_assets "$FIXTURES/release.json" "$d") && [ -z "$u" ]; }

# mkstub: a directory holding a stand-in gh in bin/. `gh api PATH` prints
# api/<PATH with / ? & = as _>, or fails like a 404 when that file is absent.
# `gh release download` copies release/*; `gh release upload` fails for a
# file whose name is in fail-upload/. Every call is logged to calls.
mkstub() { local s; s=$(mktemp -d); mkdir -p "$s/bin" "$s/api" "$s/release"
  cat >"$s/bin/gh" <<'EOF'
#!/usr/bin/env bash
s="$(cd "$(dirname "$0")/.." && pwd)"
printf '%s\n' "$*" >>"$s/calls"
if [ "${1:-}" = api ]; then
  shift; path='' q=''
  while [ $# -gt 0 ]; do
    case "$1" in
      -H) shift 2 ;;
      -q) q="$2"; shift 2 ;;
      *) path="$1"; shift ;;
    esac
  done
  f="$s/api/$(printf '%s' "$path" | tr '/?&=' '____')"
  if [ ! -f "$f" ]; then echo "gh: Not Found (HTTP 404)" >&2; exit 1; fi
  if [ -n "$q" ]; then jq -r "$q" "$f"; else cat "$f"; fi
elif [ "${1:-} ${2:-}" = "release download" ]; then
  shift 2; dir=''
  while [ $# -gt 0 ]; do
    case "$1" in
      -D) dir="$2"; shift 2 ;;
      *) shift ;;
    esac
  done
  cp "$s"/release/* "$dir"/
elif [ "${1:-} ${2:-}" = "release upload" ]; then
  for a in "$@"; do
    if [ -e "$s/fail-upload/$(basename -- "$a")" ]; then echo "upload failed: $a" >&2; exit 1; fi
  done
else
  echo "stub gh: unexpected call: $*" >&2; exit 1
fi
EOF
  chmod +x "$s/bin/gh"; echo "$s"; }
# stub_api STUB PATH: stdin becomes the answer to `gh api PATH`.
stub_api() { cat >"$1/api/$(printf '%s' "$2" | tr '/?&=' '____')"; }
SHA_A=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa SHA_B=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
SHA_T=7777777777777777777777777777777777777777
# stub_base STUB: the annotated tag v0.0.1-alpha points at SHA_A, which is on main.
stub_base() {
  echo "{\"ref\":\"refs/tags/v0.0.1-alpha\",\"object\":{\"type\":\"tag\",\"sha\":\"$SHA_T\"}}" |
    stub_api "$1" repos/o/r/git/ref/tags/v0.0.1-alpha
  echo "{\"tag\":\"v0.0.1-alpha\",\"object\":{\"type\":\"commit\",\"sha\":\"$SHA_A\"}}" |
    stub_api "$1" "repos/o/r/git/tags/$SHA_T"
  echo '{"status":"ahead"}' | stub_api "$1" "repos/o/r/compare/$SHA_A...main"; }
stub_no_runs() {
  echo '{"total_count":0,"workflow_runs":[]}' | stub_api "$1" "$(runs_path release.yml)"
  echo '{"total_count":0,"workflow_runs":[]}' | stub_api "$1" "$(runs_path release-windows.yml)"; }
runs_path() { echo "repos/o/r/actions/workflows/$1/runs?head_sha=$SHA_A&event=push&status=success"; }
# run_prepare STUB EVENT TAG HEAD_SHA: run prepare.sh against the stub.
run_prepare() { ( PATH="$1/bin:$PATH" EVENT="$2" TAG="$3" HEAD_SHA="$4" REPO=o/r WORK="$1/work" \
  GITHUB_OUTPUT="$1/out" bash "$HERE/prepare.sh" ) >"$1/stdout" 2>"$1/stderr"; }
not_ready_out() { ! grep -q '^ready=true$' "$1/out" 2>/dev/null; }

test_prepare_fails_when_gh_fails() { s=$(mkstub); ! run_prepare "$s" push v0.0.1-alpha "$SHA_A" && not_ready_out "$s"; }
test_prepare_fails_when_runs_list_fails() { s=$(mkstub); stub_base "$s"
  ! run_prepare "$s" push v0.0.1-alpha "$SHA_A" && not_ready_out "$s"; }
test_prepare_fails_when_runs_list_is_not_json() { s=$(mkstub); stub_base "$s"
  echo '<html>busy</html>' | stub_api "$s" "$(runs_path release.yml)"
  echo '<html>busy</html>' | stub_api "$s" "$(runs_path release-windows.yml)"
  ! run_prepare "$s" push v0.0.1-alpha "$SHA_A" && not_ready_out "$s"; }
test_prepare_waits_when_no_runs_yet() { s=$(mkstub); stub_base "$s"; stub_no_runs "$s"
  run_prepare "$s" push v0.0.1-alpha "$SHA_A" && grep -qx 'ready=false' "$s/out" && grep -qx 'wait Release' "$s/stderr"; }
test_prepare_resolves_tag_not_branch() { s=$(mkstub); stub_base "$s"; stub_no_runs "$s"
  echo "{\"sha\":\"$SHA_B\"}" | stub_api "$s" repos/o/r/commits/v0.0.1-alpha
  run_prepare "$s" push v0.0.1-alpha "$SHA_A" && grep -qx 'wait Release' "$s/stderr"; }
test_prepare_resolves_lightweight_tag() { s=$(mkstub); stub_base "$s"; stub_no_runs "$s"
  echo "{\"ref\":\"refs/tags/v0.0.1-alpha\",\"object\":{\"type\":\"commit\",\"sha\":\"$SHA_A\"}}" |
    stub_api "$s" repos/o/r/git/ref/tags/v0.0.1-alpha
  run_prepare "$s" push v0.0.1-alpha "$SHA_A" && grep -qx 'wait Release' "$s/stderr"; }
test_prepare_fails_without_tag() { s=$(mkstub); stub_base "$s"; stub_no_runs "$s"; rm "$s/api/repos_o_r_git_ref_tags_v0.0.1-alpha"
  ! run_prepare "$s" workflow_dispatch v0.0.1-alpha '' && not_ready_out "$s"; }

# stub_release STUB: a complete release at SHA_A. Both runs succeeded, every
# asset was uploaded by github-actions[bot] inside its run, the store format
# is 14 and there is no min-pickaxe.txt.
stub_release() { local s="$1" n
  jq -n --arg sha "$SHA_A" '{total_count: 1, workflow_runs: [{id: 1, name: "Release", event: "push",
    head_branch: "v0.0.1-alpha", head_sha: $sha, conclusion: "success",
    created_at: "2026-12-17T09:49:56Z", updated_at: "2026-12-17T10:20:30Z"}]}' | stub_api "$s" "$(runs_path release.yml)"
  jq -n --arg sha "$SHA_A" '{total_count: 1, workflow_runs: [{id: 2, name: "Release Windows", event: "push",
    head_branch: "v0.0.1-alpha", head_sha: $sha, conclusion: "success",
    created_at: "2026-12-17T09:49:56Z", updated_at: "2026-12-17T10:16:24Z"}]}' | stub_api "$s" "$(runs_path release-windows.yml)"
  for n in $(expected_assets "$FIXTURES/dist-manifest.json"); do echo "$n" >"$s/release/$n"; done
  cp "$FIXTURES/dist-manifest.json" "$s/release/dist-manifest.json"
  for n in source.tar.gz "$ZIP" p2poolv2_node-x86_64-unknown-linux-gnu.tar.xz; do
    (cd "$s/release" && sha256sum "$n" >"$n.sha256"); done
  echo old >"$s/release/sha256.sum"
  find "$s/release" -maxdepth 1 -type f -printf '%f\n' | jq -R . | jq -s --arg zip "$ZIP" '{tag_name: "v0.0.1-alpha",
    assets: [.[] | {name: ., uploader: {login: "github-actions[bot]", id: 41898282}, created_at: "2026-12-17T10:16:18Z",
    updated_at: (if . == $zip or . == $zip + ".sha256" then "2026-12-17T10:16:20Z" else "2026-12-17T10:20:22Z" end)}]}' |
    stub_api "$s" repos/o/r/releases/tags/v0.0.1-alpha
  echo 'pub const STORE_FORMAT_VERSION: u32 = 14;' | stub_api "$s" "repos/o/r/contents/p2poolv2_lib/src/store/mod.rs?ref=$SHA_A"; }
# edit_release STUB JQ: apply a jq edit to the stubbed release object.
edit_release() { local f="$1/api/repos_o_r_releases_tags_v0.0.1-alpha"; jq "$2" "$f" >"$f.new" && mv "$f.new" "$f"; }

test_prepare_signs_complete_release() { s=$(mkstub); stub_base "$s"; stub_release "$s"
  run_prepare "$s" push v0.0.1-alpha "$SHA_A" || return 1
  grep -qx 'ready=true' "$s/out" && grep -qx "dir=$s/work/sign" "$s/out" || return 1
  [ "$(cat "$s/work/sign/release.json")" = '{"tag":"v0.0.1-alpha","store_format":14,"min_pickaxe":null}' ] || return 1
  [ "$(wc -l <"$s/work/sign/SHA256SUMS.txt")" -eq 9 ] && (cd "$s/work/assets" && sha256sum -c --quiet ../sign/SHA256SUMS.txt) || return 1
  # The release object is read after the download, so an asset swapped in between is seen.
  dl=$(grep -n '^release download' "$s/calls" | cut -d: -f1); rl=$(grep -n '^api repos/o/r/releases/tags/' "$s/calls" | cut -d: -f1)
  [ -n "$dl" ] && [ -n "$rl" ] && [ "$dl" -lt "$rl" ]; }
test_prepare_refuses_asset_from_other_uploader() { s=$(mkstub); stub_base "$s"; stub_release "$s"
  edit_release "$s" '(.assets[] | select(.name == "source.tar.gz") | .uploader) = {login: "someone", id: 1}'
  ! run_prepare "$s" push v0.0.1-alpha "$SHA_A" && not_ready_out "$s" && grep -q 'source.tar.gz: uploaded by someone' "$s/stderr"; }
test_prepare_refuses_asset_updated_after_run() { s=$(mkstub); stub_base "$s"; stub_release "$s"
  edit_release "$s" "(.assets[] | select(.name == \"$ZIP\") | .updated_at) = \"2026-12-17T10:16:25Z\""
  ! run_prepare "$s" workflow_dispatch v0.0.1-alpha '' && not_ready_out "$s" && grep -q "$ZIP: updated" "$s/stderr"; }
test_prepare_refuses_download_missing_from_release() { s=$(mkstub); stub_base "$s"; stub_release "$s"
  edit_release "$s" 'del(.assets[] | select(.name == "config.sample.toml"))'
  ! run_prepare "$s" push v0.0.1-alpha "$SHA_A" && not_ready_out "$s" && grep -q 'config.sample.toml' "$s/stderr"; }
test_prepare_fails_when_release_lookup_fails() { s=$(mkstub); stub_base "$s"; stub_release "$s"
  rm "$s/api/repos_o_r_releases_tags_v0.0.1-alpha"; ! run_prepare "$s" push v0.0.1-alpha "$SHA_A" && not_ready_out "$s"; }

# run_upload STUB: run upload.sh against the stub with a signed set in STUB/sign.
run_upload() { mkdir -p "$1/sign"; for f in release.json SHA256SUMS.txt SHA256SUMS.txt.sigstore.json; do echo "$f" >"$1/sign/$f"; done
  ( PATH="$1/bin:$PATH" TAG=v0.0.1-alpha REPO=o/r DIR="$1/sign" bash "$HERE/upload.sh" ) >"$1/stdout" 2>"$1/stderr"; }
test_upload_one_file_per_call_bundle_first() { s=$(mkstub); run_upload "$s" || return 1
  [ "$(grep '^release upload' "$s/calls")" = "release upload v0.0.1-alpha -R o/r --clobber $s/sign/SHA256SUMS.txt.sigstore.json
release upload v0.0.1-alpha -R o/r --clobber $s/sign/SHA256SUMS.txt
release upload v0.0.1-alpha -R o/r --clobber $s/sign/release.json" ]; }
test_upload_stops_at_first_failure() { s=$(mkstub); mkdir -p "$s/fail-upload"; touch "$s/fail-upload/SHA256SUMS.txt"
  ! run_upload "$s" && [ "$(grep -c '^release upload' "$s/calls")" -eq 2 ] && ! grep -q 'release\.json$' "$s/calls"; }

pass=0 fail=0
for t in $(declare -F | awk '{print $3}' | grep '^test_'); do
  if "$t"; then echo "ok $t"; pass=$((pass + 1)); else echo "FAIL $t"; fail=$((fail + 1)); fi
done
echo "$pass passed, $fail failed"
[ "$fail" -eq 0 ]
