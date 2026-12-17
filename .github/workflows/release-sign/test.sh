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
test_already_signed_when_sums_and_json_match() { n=$(mktemp -d); p=$(mktemp -d); echo s >"$n/SHA256SUMS.txt"; echo j >"$n/release.json"
  cp "$n"/* "$p"/; echo b >"$p/SHA256SUMS.txt.sigstore.json"; already_signed "$n" "$p" || return 1
  echo j2 >"$n/release.json"; ! already_signed "$n" "$p"; }
test_not_signed_without_bundle() { n=$(mktemp -d); p=$(mktemp -d); echo s | tee "$n/SHA256SUMS.txt" >"$p/SHA256SUMS.txt"
  echo j | tee "$n/release.json" >"$p/release.json"; ! already_signed "$n" "$p"; }

# mkstub: a directory holding a stand-in gh in bin/. `gh api PATH` prints
# api/<PATH with / ? & = as _>, or fails like a 404 when that file is absent.
# `gh release download` copies release/*. Every call is logged to calls.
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
  exit 0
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

pass=0 fail=0
for t in $(declare -F | awk '{print $3}' | grep '^test_'); do
  if "$t"; then echo "ok $t"; pass=$((pass + 1)); else echo "FAIL $t"; fail=$((fail + 1)); fi
done
echo "$pass passed, $fail failed"
[ "$fail" -eq 0 ]
