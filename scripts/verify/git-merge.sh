#!/usr/bin/env bash
set -u

SELF_DIR=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$SELF_DIR/../.." && pwd)
NAPL_ARG=${NAPL_BIN:-}
GIT_ARG="git"
CASES=100
RUNS=50
SEED=1
TIER=linux
PROBE_ONLY=0
SELF_TEST=0
WORK="$ROOT/target/rigs/merge"
GOLDEN="$ROOT/fixtures/merge/golden"
NAPL_REV_ARG=""
MERGE_RENAMES=default
HEAD_PATH=".napl/store/HEAD"

usage() {
  printf '%s\n' 'usage: git-merge.sh [--napl <bin>] [--git <bin>] [--cases N] [--runs N] [--seed S] [--work DIR] [--golden DIR] [--napl-rev SHA] [--merge-renames default|off] [--tier linux|macos|sandbox|git-2.40] [--probe] [--self-test]' >&2
}

usage_error() {
  printf 'git-merge.sh: %s\n' "$1" >&2
  usage
  exit 2
}

without_sut() {
  printf 'git-merge.sh: %s\n' "$2" >&2
  printf '{"v":1,"rig":"V-14","status":"cannot-decide","reason":"%s","metrics":{},"thresholds":{},"sut":{"bin":null,"rev":null},"seed":%s}\n' "$1" "$SEED"
  exit 3
}

is_number() {
  case $1 in
    '' | *[!0-9]*) return 1 ;;
    *) return 0 ;;
  esac
}

resolve_exe() {
  case $1 in
    */*)
      [ -x "$1" ] || return 1
      printf '%s/%s\n' "$(cd "$(dirname "$1")" && pwd)" "$(basename "$1")"
      ;;
    *) command -v "$1" ;;
  esac
}

while [ $# -gt 0 ]; do
  case $1 in
    --napl | --git | --cases | --runs | --seed | --work | --golden | --napl-rev | --merge-renames | --tier)
      [ $# -ge 2 ] || usage_error "$1 needs a value"
      case $1 in
        --napl) NAPL_ARG=$2 ;;
        --git) GIT_ARG=$2 ;;
        --cases) CASES=$2 ;;
        --runs) RUNS=$2 ;;
        --seed) SEED=$2 ;;
        --work) WORK=$2 ;;
        --golden) GOLDEN=$2 ;;
        --napl-rev) NAPL_REV_ARG=$2 ;;
        --merge-renames) MERGE_RENAMES=$2 ;;
        --tier) TIER=$2 ;;
      esac
      shift 2
      ;;
    --probe)
      PROBE_ONLY=1
      shift
      ;;
    --self-test)
      SELF_TEST=1
      shift
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *) usage_error "unknown argument: $1" ;;
  esac
done

is_number "$CASES" || usage_error '--cases must be a positive integer'
[ "$CASES" -ge 1 ] || usage_error '--cases must be a positive integer'
is_number "$RUNS" || usage_error '--runs must be a positive integer'
[ "$RUNS" -ge 1 ] || usage_error '--runs must be a positive integer'
is_number "$SEED" || usage_error '--seed must be a non-negative integer'
case $MERGE_RENAMES in
  default | off) ;;
  *) usage_error '--merge-renames must be default or off' ;;
esac
case $TIER in
  linux | macos | sandbox | git-2.40) ;;
  *) usage_error '--tier must be linux, macos, sandbox or git-2.40' ;;
esac
[ -n "$NAPL_ARG" ] || without_sut sut-absent 'no napl binary: pass --napl <bin> or set NAPL_BIN'
NAPL=$(resolve_exe "$NAPL_ARG") || without_sut sut-absent "not an executable: $NAPL_ARG"
GIT=$(resolve_exe "$GIT_ARG") || without_sut tool-absent:git "not an executable: $GIT_ARG"
mkdir -p "$WORK" || usage_error "cannot create --work $WORK"
WORK=$(cd "$WORK" && pwd)

unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES
unset CLAUDE_CODE_SESSION_ID CODEX_THREAD_ID
export LC_ALL=C
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_TERMINAL_PROMPT=0 GIT_EDITOR=true GIT_MERGE_AUTOEDIT=no
export GIT_AUTHOR_NAME=rig GIT_AUTHOR_EMAIL=rig@example.invalid
export GIT_COMMITTER_NAME=rig GIT_COMMITTER_EMAIL=rig@example.invalid

RUN="$WORK/run"
LOGS="$RUN/logs"
STAGES="$RUN/stages.tsv"
POOL="$RUN/pool"
REPAIR_OK=0
PRECOMMIT_OK=0
RAND_STATE=$SEED
RAND_PICK=0
DETAIL=""
REBASE_STOPS=0
RM_STOPS=0
REBASE_OUTCOME=undetermined
FSCK_DETECTS_OMISSION=-1
OPS_MERGE=-1
OPS_REBASE=-1
OPS_PICK=-1
STAGE_A=-1
STAGE_B=-1
STAGE_C=-1
STAGE_B_CONTROL=-1
PC_EXIT=0
PC_OUTCOME=""
PC_REASON=""
SHAPE_SAME=0
SHAPE_MATCH=0
SHAPE_ENDOK=0
SHAPE_LINE=""
SHAPES_MATCH=0
SHAPES_CLEAN=0
SHAPES_CONFLICT=0
SHAPES_END_OK=0
SHAPES_REPAIR=0
SHAPES_REPAIR_OK=0
GOLDEN_TOTAL=0
GOLDEN_VALID=0
OBS_RUNS=0
OBS_PACK_CONFLICTS=0
OBS_MANGLED=0
OBS_THEIRS_UNREADABLE=0
RENAMES_OFF_CONTROL=-1
CLONE_DIR=""

git_in() {
  gdir=$1
  shift
  if [ "$MERGE_RENAMES" = off ]; then
    "$GIT" -C "$gdir" -c commit.gpgsign=false -c core.autocrlf=false -c core.hooksPath=/dev/null -c merge.renames=false "$@"
  else
    "$GIT" -C "$gdir" -c commit.gpgsign=false -c core.autocrlf=false -c core.hooksPath=/dev/null "$@"
  fi
}

napl_in() {
  ndir=$1
  shift
  if [ ! -d "$ndir/.napl" ]; then
    printf 'refusing to run napl outside a scratch workspace: %s\n' "$ndir" >&2
    return 99
  fi
  (cd "$ndir" && "$NAPL" "$@")
}

isolate_home() {
  mkdir -p "$RUN/home" "$RUN/data" || return 1
  export HOME="$RUN/home" XDG_DATA_HOME="$RUN/data"
}

hook_list() {
  git_in "$1" diff --cached --name-only --no-renames && git_in "$1" ls-files --cached .napl/store
}

ask_precommit() {
  hook_list "$1" | napl_in "$1" precommit >"$2" 2>"$2.err"
  PC_EXIT=$?
  PC_OUTCOME=$("$NAPL" q -r '.outcome' - <"$2" 2>/dev/null)
  PC_REASON=$("$NAPL" q -r '.reason' - <"$2" 2>/dev/null)
}

precommit_refuses_unstaged() {
  ask_precommit "$1" "$2"
  [ "$PC_EXIT" -ne 0 ] && [ "$PC_OUTCOME" = store-objects-unstaged ] && [ "$PC_REASON" = closure-incomplete ]
}

precommit_accepts_whole_store() {
  cp "$1/.git/index" "$2" || return 1
  (
    export GIT_INDEX_FILE="$2"
    git_in "$1" add .napl/store || exit 1
    ask_precommit "$1" "$3"
    [ "$PC_EXIT" -eq 0 ] && [ "$PC_OUTCOME" = success ]
  )
}

json_str() {
  printf '%s' "$1" | tr -d '\n\r\t' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'
}

record() {
  printf 'stage=%s part=%s status=%s detail=%s\n' "$1" "$2" "$3" "$4"
  printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" >>"$STAGES"
}

count_parts() {
  awk -F'\t' -v part="$1" -v status="$2" '$2 == part && $3 == status { n++ } END { print n + 0 }' "$STAGES"
}

rand_pick() {
  RAND_STATE=$(((RAND_STATE * 1103515245 + 12345) % 2147483648))
  RAND_PICK=$(((RAND_STATE / 65536) % $1))
}

has_command() {
  "$NAPL" --help 2>/dev/null | "$NAPL" q -r '.commands[].name' - 2>/dev/null | grep -qx "$1"
}

command_usage() {
  "$NAPL" --help 2>/dev/null | "$NAPL" q -r ".commands[]|select(.name==\"$1\")|.usage" - 2>/dev/null
}

detect_suts() {
  if has_command merge && command_usage merge | grep -q -- '--repair-head'; then
    REPAIR_OK=1
  fi
  if has_command precommit; then
    PRECOMMIT_OK=1
  fi
}

assert_workspace_root() {
  awdir=$(cd "$1" && pwd -P) || return 1
  [ -d "$awdir/.napl" ] || return 1
  awroot=$(cd "$awdir" && "$NAPL" init 2>/dev/null | "$NAPL" q -r '.workspaceRoot' - 2>/dev/null)
  [ "$awroot" = "$awdir" ]
}

self_test_ended_clean() {
  ec_fail=0
  RUN="$WORK/self-test-run"
  LOGS="$RUN/logs"
  rm -rf "$RUN"
  mkdir -p "$LOGS" || return 1
  isolate_home || return 1
  ec_repo="$RUN/repo"
  if ! { mk_skeleton "$ec_repo" && printf '%s\n' "$(printf 'a%.0s' $(seq 1 64))" >"$ec_repo/$HEAD_PATH" &&
    git_in "$ec_repo" add -A && git_in "$ec_repo" commit -q -m seed && git_in "$ec_repo" branch -M pr; }; then
    printf 'self-test case=ended-clean-setup want=ok got=failed\n'
    return 1
  fi
  for ec_case in 'fsck-failure|1|2|1' 'one-parent-head|0|1|1' 'correct-repair|0|2|0'; do
    ec_name=${ec_case%%|*}
    ec_rest=${ec_case#*|}
    ec_fsck=${ec_rest%%|*}
    ec_rest=${ec_rest#*|}
    ec_parents=${ec_rest%%|*}
    ec_want=${ec_rest#*|}
    STUB_FSCK_EXIT=$ec_fsck STUB_PARENTS=$ec_parents verify_clone "$ec_repo" "self-$ec_name" pr 2
    ec_got=$?
    printf 'self-test case=ended-clean-%s fsck-exit=%s head-parents=%s not-clean=%s want-not-clean=%s detail="%s"\n' "$ec_name" "$ec_fsck" "$ec_parents" "$ec_got" "$ec_want" "$DETAIL"
    if [ "$ec_got" -ne "$ec_want" ]; then
      ec_fail=1
    fi
  done
  return "$ec_fail"
}

self_test_rebase_merge_record() {
  rr_work="$WORK/self-test-rig"
  rr_out="$WORK/self-test-rig.out"
  rm -rf "$rr_work"
  bash "$0" --napl "$NAPL" --git "$GIT" --cases 1 --runs 1 --seed "$SEED" --tier "$TIER" --golden "$GOLDEN" --work "$rr_work" >"$rr_out" 2>&1
  rr_tsv="$rr_work/run/stages.tsv"
  rr_outcome=$(sed -n 's/^rebase-merge=//p' "$rr_out")
  rr_records=$(awk -F'\t' '$1 == "rebase-merge" && $2 == "repair" { n++ } END { print n + 0 }' "$rr_tsv" 2>/dev/null)
  rr_detail=$(awk -F'\t' '$1 == "rebase-merge" && $2 == "repair" { print $4; exit }' "$rr_tsv" 2>/dev/null)
  rr_pre=$(awk -F'\t' '$1 == "rebase-merge" && $2 == "precondition" { print $4; exit }' "$rr_tsv" 2>/dev/null | sed -n 's/.*stopped on [^ ]* \([0-9][0-9]*\) time(s).*/\1/p')
  rr_json=$(tail -n 1 "$rr_out" | sed -n 's/.*"rebaseMergeStops":\([0-9][0-9]*\).*/\1/p')
  printf 'self-test case=rebase-merge-record-kept outcome=%s records=%s recorded-stops=%s summary-stops=%s want=SUPPORTED,1,equal\n' "$rr_outcome" "$rr_records" "$rr_pre" "$rr_json"
  [ "$rr_outcome" = SUPPORTED ] && [ "$rr_records" = 1 ] && [ -n "$rr_pre" ] && [ "$rr_pre" = "$rr_json" ] &&
    case $rr_detail in "$rr_outcome":*) true ;; *) false ;; esac
}

self_test_layer_b() {
  lb_fail=0
  lb_real=$NAPL
  lb_repo="$RUN/repo"
  lb_stand_in="$RUN/stand-in-precommit.sh"
  # shellcheck disable=SC2016
  printf '%s\n' \
    '#!/usr/bin/env bash' \
    'if [ "${1-}" = --help ] && [ -n "${STAND_IN_HIDE-}" ]; then "$STUB_REAL_NAPL" --help | "$STUB_REAL_NAPL" q -c ".commands |= map(select(.name != \"precommit\"))" -; exit; fi' \
    'if [ "${1-}" = precommit ]; then cat >/dev/null; printf "%s\n" "$STAND_IN_BODY"; exit "$STAND_IN_EXIT"; fi' \
    'exec "$STUB_REAL_NAPL" "$@"' >"$lb_stand_in"
  chmod +x "$lb_stand_in" || return 1
  NAPL=$lb_stand_in
  for lb_hide in '' 1; do
    PRECOMMIT_OK=0
    STAND_IN_HIDE=$lb_hide detect_suts
    lb_want=1
    [ -z "$lb_hide" ] || lb_want=0
    printf 'self-test case=precommit-detected hidden=%s got=%s want=%s\n' "${lb_hide:-0}" "$PRECOMMIT_OK" "$lb_want"
    [ "$PRECOMMIT_OK" -eq "$lb_want" ] || lb_fail=1
  done
  lb_unstaged='{"outcome":"store-objects-unstaged","reason":"closure-incomplete"}'
  for lb_case in \
    "unstaged-refusal;1;$lb_unstaged;0;1" \
    'other-outcome;1;{"outcome":"spec-unexplained","reason":"closure-incomplete"};1;1' \
    'other-reason;1;{"outcome":"store-objects-unstaged","reason":"commit-gate"};1;1' \
    "exit-zero;0;$lb_unstaged;1;1" \
    'success;0;{"outcome":"success"};1;0' \
    'crash-without-json;35;;1;1'; do
    IFS=';' read -r lb_name lb_exit lb_body lb_want_refused lb_want_accepted <<<"$lb_case"
    STAND_IN_EXIT=$lb_exit STAND_IN_BODY=$lb_body precommit_refuses_unstaged "$lb_repo" "$LOGS/self-$lb_name.out"
    lb_refused=$?
    STAND_IN_EXIT=$lb_exit STAND_IN_BODY=$lb_body precommit_accepts_whole_store "$lb_repo" "$RUN/self-$lb_name.index" "$LOGS/self-$lb_name.control.out"
    lb_accepted=$?
    printf 'self-test case=layer-b-%s not-caught=%s want=%s control-refused=%s want=%s\n' "$lb_name" "$lb_refused" "$lb_want_refused" "$lb_accepted" "$lb_want_accepted"
    [ "$lb_refused" -eq "$lb_want_refused" ] && [ "$lb_accepted" -eq "$lb_want_accepted" ] || lb_fail=1
  done
  NAPL=$lb_real
  return "$lb_fail"
}

self_test() {
  st_fail=0
  export STUB_REAL_NAPL=$NAPL STUB_LOG="$WORK/self-test.log"
  NAPL="$ROOT/fixtures/merge/stub/napl-repair-stub.sh"
  self_test_ended_clean || st_fail=1
  self_test_layer_b || st_fail=1
  self_test_rebase_merge_record || st_fail=1
  if [ "$st_fail" -eq 0 ]; then
    printf 'self-test: ok\n'
  else
    printf 'self-test: failed\n'
  fi
  exit "$st_fail"
}

tier_blocker() {
  case $1 in
    linux) [ "$(uname -s)" = Linux ] || printf 'tool-absent:linux-host' ;;
    macos) [ "$(uname -s)" = Darwin ] || printf 'tool-absent:macos-host' ;;
    git-2.40)
      case $("$GIT" --version) in
        'git version 2.40.'*) ;;
        *) printf 'tool-absent:git-2.40' ;;
      esac
      ;;
    *) printf 'infra:sandbox-repository-not-configured' ;;
  esac
}

legs_not_run() {
  lsep=''
  printf '{'
  for leg in linux macos sandbox git-2.40; do
    [ "$leg" = "$TIER" ] && continue
    why=$(tier_blocker "$leg")
    if [ -z "$why" ]; then
      [ "$leg" = git-2.40 ] && [ "$TIER" != sandbox ] && continue
      why="not-run:--tier $leg"
    fi
    printf '%s"%s":"%s"' "$lsep" "$leg" "$(json_str "$why")"
    lsep=','
  done
  printf '}'
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  else
    shasum -a 256 "$1" | cut -d' ' -f1
  fi
}

mk_skeleton() {
  sdir=$1
  mkdir -p "$sdir" || return 1
  for sub in attempts locks markers notes objects tmp; do
    mkdir -p "$sdir/.napl/store/$sub" || return 1
  done
  "$GIT" init -q "$sdir" || return 1
  "$GIT" -C "$sdir" symbolic-ref HEAD refs/heads/main || return 1
  printf '%s\n' \
    '.napl/store/objects/** -text -diff linguist-generated' \
    '.napl/store/HEAD binary' \
    '.napl/store/notes/** -text' \
    '.napl/attribution/*.yaml -text' >"$sdir/.gitattributes"
  printf '%s\n' '.napl/staging/' '.napl/store/tmp/' >"$sdir/.gitignore"
}

write_prompt() {
  wdir=$1
  wmod=$2
  wtag=$3
  mkdir -p "$wdir/crates/$wmod" || return 1
  printf -- '---\nmodule: %s\ndeps: []\nroots: [%s]\ntargets: [rust]\n---\n# %s\n\nRevision %s of the module prose. It stays short.\n' \
    "$wmod" "$wmod" "$wmod" "$wtag" >"$wdir/crates/$wmod/$wmod.napl"
}

spec_change() {
  cdir=$1
  cmod=$2
  ctag=$3
  before=$(cat "$cdir/$HEAD_PATH" 2>/dev/null)
  write_prompt "$cdir" "$cmod" "$ctag" || return 1
  cand="$RUN/cand/$cmod-$ctag"
  rm -rf "$cand"
  mkdir -p "$cand/crates/$cmod/src" || return 1
  printf 'pub fn rev() -> &'"'"'static str {\n    "%s"\n}\n' "$ctag" >"$cand/crates/$cmod/src/api.rs"
  napl_in "$cdir" add "$cand" --module "$cmod" --no-verify >"$LOGS/add.out" 2>&1 || return 1
  napl_in "$cdir" commit >"$LOGS/commit.out" 2>&1 || return 1
  after=$(cat "$cdir/$HEAD_PATH" 2>/dev/null)
  [ -n "$after" ] && [ "$before" != "$after" ]
}

commit_all() {
  git_in "$1" add -A || return 1
  git_in "$1" commit -q -m "$2"
}

land() {
  spec_change "$1" "$2" "$3" || return 1
  commit_all "$1" "spec: $2 $3" || return 1
  git_in "$1" tag "$4"
}

build_pool() {
  mk_skeleton "$POOL" || return 1
  assert_workspace_root "$POOL" || return 1
  land "$POOL" base b0 base-b0 || return 1
  land "$POOL" other o0 base-tip || return 1
  git_in "$POOL" checkout -q -b prchain || return 1
  land "$POOL" other p1 pr1 || return 1
  land "$POOL" other p2 pr2 || return 1
  land "$POOL" other p3 pr3 || return 1
  git_in "$POOL" checkout -q -b advbase base-tip || return 1
  land "$POOL" base m1 adv-base-1 || return 1
  land "$POOL" base m2 adv-base-2 || return 1
  git_in "$POOL" checkout -q -b advother base-tip || return 1
  land "$POOL" other m1 adv-other-1 || return 1
  land "$POOL" other m2 adv-other-2 || return 1
  git_in "$POOL" checkout -q main
}

copy_pool() {
  rm -rf "$1"
  mkdir -p "$(dirname "$1")" || return 1
  cp -a "$POOL" "$1" && assert_workspace_root "$1"
}

unmerged_paths() {
  git_in "$1" ls-files -u | cut -f2 | sort -u
}

check_clean_state() {
  [ -z "$(unmerged_paths "$1")" ]
}

check_head_unmerged() {
  crepo=$1
  cptr=$2
  unmerged=$(unmerged_paths "$crepo")
  if ! printf '%s\n' "$unmerged" | grep -qx "$HEAD_PATH"; then
    DETAIL="HEAD is not unmerged, unmerged=[$(printf '%s' "$unmerged" | tr '\n' ' ')]"
    return 1
  fi
  ours_blob=$(git_in "$crepo" show ":2:$HEAD_PATH" 2>/dev/null)
  work_head=$(cat "$crepo/$HEAD_PATH")
  if [ "$ours_blob" != "$work_head" ]; then
    DETAIL="working-tree HEAD is not the ours hash"
    return 1
  fi
  markers=$(grep -c '^<<<<<<<' "$crepo/$HEAD_PATH")
  if [ "$markers" != "0" ]; then
    DETAIL="conflict markers written into HEAD"
    return 1
  fi
  theirs=$(git_in "$crepo" show "$cptr:$HEAD_PATH" 2>/dev/null)
  if ! printf '%s' "$theirs" | grep -Eq '^[0-9a-f]{64}$'; then
    DETAIL="$cptr:$HEAD_PATH is not a 64-hex hash"
    return 1
  fi
  if [ "$theirs" = "$work_head" ]; then
    DETAIL="theirs hash equals ours hash"
    return 1
  fi
  DETAIL="$HEAD_PATH unmerged as a binary file, ours hash in place, no conflict markers, $cptr:$HEAD_PATH is a distinct 64-hex hash"
  return 0
}

snapshot_readable() {
  [ "$(napl_in "$1" show "$2" 2>/dev/null | "$NAPL" q -r '.kind' - 2>/dev/null)" = snapshot ]
}

observe_conflict_store() {
  orepo=$1
  optr=$2
  olabel=$3
  opacks=$(unmerged_paths "$orepo" | grep -c '^\.napl/store/objects/')
  omangled=0
  for pf in "$orepo"/.napl/store/objects/pack/*.naplpack; do
    [ -f "$pf" ] || continue
    pname=$(basename "$pf" .naplpack)
    if [ "${pname#pack-}" != "$(sha256_of "$pf")" ]; then
      omangled=$((omangled + 1))
    fi
  done
  oours_ok=0
  otheirs_ok=0
  snapshot_readable "$orepo" "$(cat "$orepo/$HEAD_PATH")" && oours_ok=1
  snapshot_readable "$orepo" "$(git_in "$orepo" show "$optr:$HEAD_PATH" 2>/dev/null)" && otheirs_ok=1
  OBS_RUNS=$((OBS_RUNS + 1))
  [ "$opacks" -gt 0 ] && OBS_PACK_CONFLICTS=$((OBS_PACK_CONFLICTS + 1))
  [ "$omangled" -gt 0 ] && OBS_MANGLED=$((OBS_MANGLED + 1))
  [ "$otheirs_ok" -eq 0 ] && OBS_THEIRS_UNREADABLE=$((OBS_THEIRS_UNREADABLE + 1))
  printf 'observation=conflicted-store stage=%s unmergedStorePaths=%s mangledPacks=%s oursSnapshotReadable=%s theirsSnapshotReadable=%s\n' \
    "$olabel" "$opacks" "$omangled" "$oours_ok" "$otheirs_ok"
}

clone_of() {
  clone_dest="$RUN/clones/$2"
  rm -rf "$clone_dest"
  mkdir -p "$RUN/clones" || return 1
  "$GIT" clone -q -b "$3" "$1" "$clone_dest" >>"$LOGS/clone.out" 2>&1 || return 1
  assert_workspace_root "$clone_dest" || return 1
  CLONE_DIR=$clone_dest
}

verify_clone() {
  vrepo=$1
  vtag=$2
  vbranch=$3
  vparents=$4
  clone_of "$vrepo" "$vtag" "$vbranch" || {
    DETAIL="clone failed"
    return 1
  }
  napl_in "$CLONE_DIR" fsck >"$LOGS/fsck-$vtag.out" 2>&1 || {
    DETAIL="fsck failed in a fresh clone"
    return 1
  }
  vhead=$(cat "$CLONE_DIR/$HEAD_PATH")
  nparents=$(napl_in "$CLONE_DIR" show "$vhead" 2>/dev/null | "$NAPL" q '.body.parents|length' - 2>/dev/null)
  if [ "$nparents" != "$vparents" ]; then
    DETAIL="HEAD snapshot has $nparents parents, want $vparents"
    return 1
  fi
  DETAIL="fsck exit 0 and HEAD snapshot has $vparents parents in a fresh clone"
}

repair_step() {
  rrepo=$1
  rptr=$2
  rtag=$3
  rtheirs=$(git_in "$rrepo" show "$rptr:$HEAD_PATH") || return 1
  napl_in "$rrepo" merge --repair-head --theirs "$rtheirs" >"$LOGS/repair-$rtag.out" 2>&1 || return 1
  git_in "$rrepo" add .napl/store
}

repair_merge() {
  repair_step "$1" MERGE_HEAD "$2" || return 1
  git_in "$1" commit -q --no-edit
}

repair_cherry_pick() {
  repair_step "$1" CHERRY_PICK_HEAD "$2" || return 1
  git_in "$1" cherry-pick --continue >>"$LOGS/repair-$2.out" 2>&1
}

rebase_in_progress() {
  [ -d "$1/.git/rebase-merge" ] || [ -d "$1/.git/rebase-apply" ]
}

repair_rebase() {
  rbrepo=$1
  rbtag=$2
  REBASE_STOPS=0
  while rebase_in_progress "$rbrepo"; do
    REBASE_STOPS=$((REBASE_STOPS + 1))
    [ "$REBASE_STOPS" -le 12 ] || return 1
    repair_step "$rbrepo" REBASE_HEAD "$rbtag-$REBASE_STOPS" || return 1
    git_in "$rbrepo" rebase --continue >>"$LOGS/repair-$rbtag.out" 2>&1
  done
}

resolve_all_ours() {
  for upath in $(unmerged_paths "$1"); do
    git_in "$1" checkout -q --ours -- "$upath" 2>/dev/null
    git_in "$1" add -A -- "$upath" 2>/dev/null || git_in "$1" rm -q -- "$upath" 2>/dev/null
  done
}

simulate_update_commit() {
  git_in "$1" merge --abort >/dev/null 2>&1
  git_in "$1" merge -s ours --no-edit "$2" >>"$LOGS/simulate.out" 2>&1
}

final_merge() {
  fmrepo=$1
  fmkind=$2
  fmwork=$3
  fmlog=$4
  if [ "$fmkind" = squash ]; then
    git_in "$fmrepo" merge --squash "$fmwork" >"$LOGS/$fmlog.final.out" 2>&1 || return 1
    git_in "$fmrepo" commit -q -m "squash $fmwork" || return 1
  else
    git_in "$fmrepo" merge --no-ff --no-edit "$fmwork" >"$LOGS/$fmlog.final.out" 2>&1 || return 1
  fi
  check_clean_state "$fmrepo" && [ "$(git_in "$fmrepo" show "HEAD:$HEAD_PATH")" = "$(git_in "$fmrepo" show "$fmwork:$HEAD_PATH")" ]
}

repair_absent() {
  record "$1" repair cannot-decide 'sut-absent: napl merge --repair-head is not in the command registry'
}

stage_golden() {
  if ! command -v node >/dev/null 2>&1; then
    record golden-fixtures precondition cannot-decide 'tool-absent:node'
    return
  fi
  node --experimental-strip-types "$ROOT/fixtures/merge/validate-golden.ts" "$GOLDEN" >"$LOGS/golden.out" 2>"$LOGS/golden.err"
  grc=$?
  GOLDEN_TOTAL=$(awk '/^golden: / { print $2 }' "$LOGS/golden.out")
  GOLDEN_VALID=$(awk '/^golden: / { print $4 }' "$LOGS/golden.out")
  GOLDEN_TOTAL=${GOLDEN_TOTAL:-0}
  GOLDEN_VALID=${GOLDEN_VALID:-0}
  if [ "$grc" -eq 0 ] && [ "$GOLDEN_TOTAL" -eq 40 ] && [ "$GOLDEN_VALID" -eq 40 ]; then
    record golden-fixtures precondition pass "40 of 40 golden cases validate against fixtures/merge/SCHEMA.md and cite their 01 section 8.2 rule"
  else
    record golden-fixtures precondition fail "validator exit $grc, $GOLDEN_VALID of $GOLDEN_TOTAL valid (want 40 of 40), see $LOGS/golden.out"
  fi
}

stop_stage() {
  sname=$1
  sdesc=$2
  sptr=$3
  srepo=$4
  src=$5
  if [ "$src" -eq 0 ]; then
    record "$sname" precondition fail "$sdesc exited 0: $HEAD_PATH did not stop it"
    return 1
  fi
  if ! check_head_unmerged "$srepo" "$sptr"; then
    record "$sname" precondition fail "$DETAIL"
    return 1
  fi
  record "$sname" precondition pass "$sdesc exit $src; $DETAIL"
  observe_conflict_store "$srepo" "$sptr" "$sname"
  return 0
}

stage_merge() {
  sname=merge
  srepo="$RUN/$sname/repo"
  if ! { copy_pool "$srepo" && git_in "$srepo" checkout -q -b ours adv-base-1; }; then
    record $sname precondition fail 'could not prepare the scratch repository'
    return
  fi
  git_in "$srepo" merge --no-edit pr1 >"$LOGS/$sname.merge.out" 2>&1
  stop_stage $sname 'git merge' MERGE_HEAD "$srepo" $? || return
  if [ "$REPAIR_OK" -eq 0 ]; then
    repair_absent "$sname"
  elif repair_merge "$srepo" "$sname" && verify_clone "$srepo" "$sname" ours 2; then
    record "$sname" repair pass "$DETAIL"
  else
    record "$sname" repair fail "${DETAIL:-repair command failed}"
  fi
}

stage_binary_control() {
  sname=merge-binary-attribute-control
  srepo="$RUN/$sname/repo"
  attr=$(git_in "$RUN/merge/repo" check-attr binary -- "$HEAD_PATH" 2>/dev/null)
  if ! { copy_pool "$srepo" && git_in "$srepo" checkout -q -b ours adv-base-1; }; then
    record "$sname" precondition fail 'could not prepare the scratch repository'
    return
  fi
  printf '%s\n' '.napl/store/objects/** -text -diff linguist-generated' >"$srepo/.gitattributes"
  git_in "$srepo" merge --no-edit pr1 >"$LOGS/$sname.merge.out" 2>&1
  markers=$(grep -c '^<<<<<<<' "$srepo/$HEAD_PATH")
  case $attr in
    *': binary: set') ;;
    *)
      record "$sname" precondition fail "git check-attr does not report .napl/store/HEAD as binary: $attr"
      return
      ;;
  esac
  if [ "$markers" -gt 0 ]; then
    record "$sname" precondition pass "check-attr reports $HEAD_PATH as binary; with that attribute line removed the same merge writes conflict markers into HEAD, so the binary marking is what holds the pointer unmerged without markers"
  else
    record "$sname" precondition fail 'with the binary attribute removed the merge did not write conflict markers into HEAD'
  fi
}

stage_rebase() {
  sname=rebase
  srepo="$RUN/$sname/repo"
  if ! { copy_pool "$srepo" && git_in "$srepo" checkout -q -b theirs pr1; }; then
    record "$sname" precondition fail 'could not prepare the scratch repository'
    return
  fi
  git_in "$srepo" rebase adv-base-1 >"$LOGS/$sname.rebase.out" 2>&1
  stop_stage "$sname" 'git rebase' REBASE_HEAD "$srepo" "$?" || return
  if [ "$REPAIR_OK" -eq 0 ]; then
    repair_absent "$sname"
  elif repair_rebase "$srepo" "$sname" && verify_clone "$srepo" "$sname" theirs 2; then
    record "$sname" repair pass "$DETAIL"
  else
    record "$sname" repair fail "${DETAIL:-repair command failed}"
  fi
}

stage_cherry_pick() {
  sname=cherry-pick
  srepo="$RUN/$sname/repo"
  if ! { copy_pool "$srepo" && git_in "$srepo" checkout -q -b trunk adv-base-1; }; then
    record "$sname" precondition fail 'could not prepare the scratch repository'
    return
  fi
  git_in "$srepo" cherry-pick pr1 >"$LOGS/$sname.pick.out" 2>&1
  stop_stage "$sname" 'git cherry-pick' CHERRY_PICK_HEAD "$srepo" "$?" || return
  if [ "$REPAIR_OK" -eq 0 ]; then
    repair_absent "$sname"
  elif repair_cherry_pick "$srepo" "$sname" && verify_clone "$srepo" "$sname" trunk 2; then
    record "$sname" repair pass "$DETAIL"
  else
    record "$sname" repair fail "${DETAIL:-repair command failed}"
  fi
}

stage_update_branch() {
  sname=$1
  fkind=$2
  srepo="$RUN/$sname/repo"
  if ! { copy_pool "$srepo" && git_in "$srepo" checkout -q -b work pr1; }; then
    record "$sname" precondition fail 'could not prepare the scratch repository'
    return
  fi
  git_in "$srepo" merge --no-edit adv-base-1 >"$LOGS/$sname.update.out" 2>&1
  urc=$?
  if [ "$urc" -eq 0 ] || ! check_head_unmerged "$srepo" MERGE_HEAD; then
    record "$sname" precondition fail "the update-branch merge did not stop on $HEAD_PATH (exit $urc) ${DETAIL:-}"
    return
  fi
  observe_conflict_store "$srepo" MERGE_HEAD "$sname"
  stopped_detail=$DETAIL
  pr_blob=$(git_in "$srepo" show "work:$HEAD_PATH")
  if ! simulate_update_commit "$srepo" adv-base-1 || ! git_in "$srepo" merge-base --is-ancestor adv-base-1 work; then
    record "$sname" precondition fail 'could not simulate the update-branch commit'
    return
  fi
  git_in "$srepo" checkout -q -B trunk adv-base-1 || return
  if ! final_merge "$srepo" "$fkind" work "$sname" || [ "$(git_in "$srepo" show "HEAD:$HEAD_PATH")" != "$pr_blob" ]; then
    record "$sname" precondition fail "the $fkind merge after the update-branch commit did not complete cleanly or trunk does not hold the PR HEAD"
    return
  fi
  record "$sname" precondition pass "the update-branch merge stopped on HEAD ($stopped_detail); after a simulated update commit (git merge -s ours, a placeholder for the repair, not a merge snapshot) the $fkind merge ran clean and trunk holds the PR HEAD"
  if [ "$REPAIR_OK" -eq 0 ]; then
    repair_absent "$sname"
    return
  fi
  repair_update_branch "$sname" "$fkind"
}

repair_update_branch() {
  rname=$1
  rkind=$2
  rrepo="$RUN/$rname/repair-repo"
  if ! { copy_pool "$rrepo" && git_in "$rrepo" checkout -q -b work pr1; }; then
    record "$rname" repair fail 'could not prepare the scratch repository'
    return
  fi
  git_in "$rrepo" merge --no-edit adv-base-1 >"$LOGS/$rname.repair-update.out" 2>&1
  if ! repair_merge "$rrepo" "$rname"; then
    record "$rname" repair fail 'the update-branch repair step failed'
    return
  fi
  git_in "$rrepo" checkout -q -B trunk adv-base-1 || return
  if ! final_merge "$rrepo" "$rkind" work "$rname"; then
    record "$rname" repair fail "the $rkind merge after the repaired update commit did not complete cleanly"
    return
  fi
  if verify_clone "$rrepo" "$rname" trunk 2; then
    record "$rname" repair pass "$DETAIL"
  else
    record "$rname" repair fail "$DETAIL"
  fi
}

stage_rebase_merge() {
  sname=rebase-merge
  srepo="$RUN/$sname/repo"
  if ! { copy_pool "$srepo" && git_in "$srepo" checkout -q -b pr pr3; }; then
    record $sname precondition fail 'could not prepare the scratch repository'
    return
  fi
  git_in "$srepo" rebase adv-base-1 >"$LOGS/$sname.rebase.out" 2>&1
  mrc=$?
  if [ "$mrc" -eq 0 ] || ! check_head_unmerged "$srepo" REBASE_HEAD; then
    record $sname precondition fail "the first replay did not stop on $HEAD_PATH (exit $mrc) ${DETAIL:-}"
    return
  fi
  first_detail=$DETAIL
  observe_conflict_store "$srepo" REBASE_HEAD $sname
  stops=1
  turns=0
  while rebase_in_progress "$srepo" && [ "$turns" -lt 12 ]; do
    turns=$((turns + 1))
    resolve_all_ours "$srepo"
    git_in "$srepo" rebase --continue >>"$LOGS/$sname.rebase.out" 2>&1
    if rebase_in_progress "$srepo" && [ -n "$(unmerged_paths "$srepo")" ]; then
      stops=$((stops + 1))
    fi
  done
  if rebase_in_progress "$srepo"; then
    record $sname precondition fail 'the placeholder-resolved rebase did not finish'
    return
  fi
  REBASE_STOPS=$stops
  RM_STOPS=$stops
  record $sname precondition pass "rebasing a 3-commit spec PR onto a moved base stopped on $HEAD_PATH $stops time(s), with placeholder resolutions (checkout --ours) between stops; first stop: $first_detail"
  if [ "$REPAIR_OK" -eq 0 ]; then
    repair_absent $sname
    return
  fi
  repair_rebase_merge
}

repair_rebase_merge() {
  rrepo="$RUN/rebase-merge/repair-repo"
  if ! { copy_pool "$rrepo" && git_in "$rrepo" checkout -q -b pr pr3; }; then
    record rebase-merge repair fail 'could not prepare the scratch repository'
    return
  fi
  git_in "$rrepo" rebase adv-base-1 >"$LOGS/rebase-merge.repair-rebase.out" 2>&1
  if repair_rebase "$rrepo" rebase-merge && verify_clone "$rrepo" rebase-merge pr 2; then
    REBASE_OUTCOME=SUPPORTED
    record rebase-merge repair pass "SUPPORTED: $DETAIL after $REBASE_STOPS repaired stops"
  else
    REBASE_OUTCOME=OFF
    record rebase-merge repair pass "OFF: a rebase merge does not carry the PR merge snapshot (${DETAIL:-repair refused}); C-27 documents turning rebase merging off"
  fi
}

stage_renames_off_control() {
  sname=merge-renames-off-control
  srepo="$RUN/$sname/repo"
  if ! { copy_pool "$srepo" && git_in "$srepo" checkout -q -b ours adv-base-1; }; then
    record $sname precondition fail 'could not prepare the scratch repository'
    return
  fi
  "$GIT" -C "$srepo" -c commit.gpgsign=false -c merge.renames=false merge --no-edit pr1 >"$LOGS/$sname.merge.out" 2>&1
  crc=$?
  unmerged=$(unmerged_paths "$srepo")
  if [ "$crc" -ne 0 ] && [ "$unmerged" = "$HEAD_PATH" ] && check_head_unmerged "$srepo" MERGE_HEAD && snapshot_readable "$srepo" "$theirs"; then
    RENAMES_OFF_CONTROL=1
    record $sname precondition pass 'with merge.renames=false only HEAD is unmerged, both packs are intact and theirs snapshot is readable in the conflicted tree'
  else
    RENAMES_OFF_CONTROL=0
    record $sname precondition fail "with merge.renames=false the merge did not leave exactly HEAD unmerged with a readable theirs snapshot (exit $crc, unmerged=[$(printf '%s' "$unmerged" | tr '\n' ' ')])"
  fi
}

stage_staging() {
  sname=staging
  crepo="$RUN/$sname/control"
  orepo="$RUN/$sname/omitted"
  if ! { copy_pool "$crepo" && git_in "$crepo" checkout -q -b trunk base-tip && spec_change "$crepo" base s1 && commit_all "$crepo" 'spec: base s1, store staged'; }; then
    record $sname precondition fail 'could not land the control spec change'
    return
  fi
  if ! { copy_pool "$orepo" && git_in "$orepo" checkout -q -b trunk base-tip && spec_change "$orepo" base s1; }; then
    record $sname precondition fail 'could not land the omission spec change'
    return
  fi
  if ! { git_in "$orepo" add "$HEAD_PATH" crates && git_in "$orepo" commit -q -m 'spec: base s1, pack not staged'; }; then
    record $sname precondition fail 'could not commit the omission'
    return
  fi
  if ! { clone_of "$crepo" staging-control trunk && control_dir=$CLONE_DIR && clone_of "$orepo" staging-omitted trunk && omitted_dir=$CLONE_DIR; }; then
    record $sname precondition fail 'could not clone the control or the omission'
    return
  fi
  napl_in "$control_dir" fsck >"$LOGS/staging.control-fsck.out" 2>&1
  control_fsck=$?
  snapshot_readable "$control_dir" "$(cat "$control_dir/$HEAD_PATH")"
  control_show=$?
  snapshot_readable "$omitted_dir" "$(cat "$omitted_dir/$HEAD_PATH")"
  omitted_show=$?
  napl_in "$omitted_dir" fsck >"$LOGS/staging.omitted-fsck.out" 2>&1
  omitted_fsck=$?
  if [ "$control_fsck" -eq 0 ] && [ "$control_show" -eq 0 ] && [ "$omitted_show" -ne 0 ]; then
    record $sname precondition pass "complete commit: fsck exit 0 and HEAD resolves; pack not staged: HEAD names a snapshot that the fresh clone lacks"
  else
    record $sname precondition fail "control fsck=$control_fsck headResolves=$((1 - control_show)), omission headResolves=$((1 - omitted_show))"
    return
  fi
  if [ "$omitted_fsck" -eq 0 ]; then
    FSCK_DETECTS_OMISSION=0
    printf 'observation=fsck-blind-to-missing-head stage=%s detail=%s\n' "$sname" 'napl fsck exits 0 on a fresh clone whose HEAD names an absent snapshot, so ADR-21 layer (c) cannot rely on fsck as it stands'
  else
    FSCK_DETECTS_OMISSION=1
  fi
  if [ "$REPAIR_OK" -eq 0 ]; then
    record $sname repair cannot-decide 'sut-absent: layers (a) merge --repair-head output and (c) fsck on the repaired PR head need napl merge --repair-head, which is absent at this revision'
    return
  fi
  repair_staging
}

layer_a_names_omitted() {
  lrepo=$1
  lout=$2
  lomit=$(git_in "$lrepo" ls-files --others --exclude-standard -- .napl/store/objects)
  [ -n "$lomit" ] || return 1
  "$NAPL" q -r '.stage[]' - <"$lout" >"$lout.stage" 2>/dev/null || return 1
  ! printf '%s\n' "$lomit" | grep -qvxF -f "$lout.stage"
}

repair_staging() {
  caught_a=0
  caught_b=0
  caught_c=0
  control_b=0
  missed_b=""
  runs=20
  i=1
  while [ "$i" -le "$runs" ]; do
    rrepo="$RUN/staging/repair-$i"
    if ! { copy_pool "$rrepo" && git_in "$rrepo" checkout -q -b ours adv-base-1; }; then
      break
    fi
    git_in "$rrepo" merge --no-edit pr1 >"$LOGS/staging.repair-$i.merge.out" 2>&1
    theirs=$(git_in "$rrepo" show "MERGE_HEAD:$HEAD_PATH")
    napl_in "$rrepo" merge --repair-head --theirs "$theirs" >"$LOGS/staging.repair-$i.out" 2>"$LOGS/staging.repair-$i.err" || break
    git_in "$rrepo" add "$HEAD_PATH"
    if layer_a_names_omitted "$rrepo" "$LOGS/staging.repair-$i.out"; then
      caught_a=$((caught_a + 1))
    fi
    if [ "$PRECOMMIT_OK" -eq 1 ]; then
      if precommit_refuses_unstaged "$rrepo" "$LOGS/staging.repair-$i.precommit.out"; then
        caught_b=$((caught_b + 1))
      else
        missed_b="; layer (b) answered exit=$PC_EXIT outcome=$PC_OUTCOME reason=$PC_REASON to the omission"
      fi
      if precommit_accepts_whole_store "$rrepo" "$RUN/staging/repair-$i.index" "$LOGS/staging.repair-$i.control.out"; then
        control_b=$((control_b + 1))
      fi
    fi
    git_in "$rrepo" commit -q --no-edit
    clone_of "$rrepo" "staging-repair-$i" ours || break
    if ! napl_in "$CLONE_DIR" fsck >"$LOGS/staging.repair-$i.fsck.out" 2>&1; then
      caught_c=$((caught_c + 1))
    fi
    i=$((i + 1))
  done
  STAGE_A=$caught_a
  STAGE_C=$caught_c
  if [ "$PRECOMMIT_OK" -eq 1 ]; then
    STAGE_B=$caught_b
    STAGE_B_CONTROL=$control_b
  fi
  if [ "$caught_a" -ne "$runs" ] || [ "$caught_c" -ne "$runs" ] || { [ "$PRECOMMIT_OK" -eq 1 ] && { [ "$caught_b" -ne "$runs" ] || [ "$control_b" -ne "$runs" ]; }; }; then
    record staging repair fail "layers caught the omission (a=$caught_a b=$caught_b c=$caught_c of $runs); layer (b) accepted the whole store in $control_b of $runs$missed_b"
  elif [ "$PRECOMMIT_OK" -eq 0 ]; then
    record staging repair cannot-decide "sut-absent: layer (b) napl precommit is not in the command registry; layers (a) and (c) caught the omission in $runs of $runs runs"
  else
    record staging repair pass "all three layers caught the omission in $runs of $runs runs; layer (b) refused it as store-objects-unstaged/closure-incomplete and accepted the whole store"
  fi
}

shape_op_name() {
  case $1 in
    0) printf 'merge' ;;
    1) printf 'rebase' ;;
    2) printf 'cherry-pick' ;;
    3) printf 'squash' ;;
    *) printf 'no-ff' ;;
  esac
}

shape_finish() {
  fsop=$1
  frepo=$2
  ftag=$3
  fadv=$4
  if [ "$REPAIR_OK" -eq 0 ]; then
    case $fsop in
      0 | 1 | 2) return 0 ;;
      3) simulate_update_commit "$frepo" "$fadv" && git_in "$frepo" checkout -q -B trunk "$fadv" && final_merge "$frepo" squash work "$ftag" ;;
      *) simulate_update_commit "$frepo" "$fadv" && git_in "$frepo" checkout -q -B trunk "$fadv" && final_merge "$frepo" no-ff work "$ftag" ;;
    esac
    return
  fi
  case $fsop in
    0) repair_merge "$frepo" "$ftag" && verify_clone "$frepo" "$ftag" trunk 2 ;;
    1) repair_rebase "$frepo" "$ftag" && verify_clone "$frepo" "$ftag" work 2 ;;
    2) repair_cherry_pick "$frepo" "$ftag" && verify_clone "$frepo" "$ftag" trunk 2 ;;
    3) repair_merge "$frepo" "$ftag" && git_in "$frepo" checkout -q -B trunk "$fadv" && final_merge "$frepo" squash work "$ftag" && verify_clone "$frepo" "$ftag" trunk 2 ;;
    *) repair_merge "$frepo" "$ftag" && git_in "$frepo" checkout -q -B trunk "$fadv" && final_merge "$frepo" no-ff work "$ftag" && verify_clone "$frepo" "$ftag" trunk 2 ;;
  esac
}

run_shape() {
  sidx=$1
  sforce=${2:--1}
  SHAPE_MATCH=0
  SHAPE_ENDOK=0
  rand_pick 5
  sop=$RAND_PICK
  rand_pick 3
  sadv=$RAND_PICK
  rand_pick 3
  scommits=$((RAND_PICK + 1))
  rand_pick 100
  if [ "$RAND_PICK" -lt 15 ]; then
    ssame=1
  else
    ssame=0
  fi
  if [ "$sforce" -ge 0 ]; then
    sop=$sforce
    ssame=0
    [ "$sadv" -ge 1 ] || sadv=1
  fi
  opname=$(shape_op_name "$sop")
  srepo="$RUN/shapes/s$sidx"
  desc="shape=$sidx op=$opname advances=$sadv prCommits=$scommits sameModule=$ssame"
  if [ "$sadv" -eq 0 ]; then
    adv=base-tip
  elif [ "$ssame" -eq 1 ]; then
    adv=adv-other-$sadv
  else
    adv=adv-base-$sadv
  fi
  if [ "$sadv" -ge 1 ]; then
    want_stop=1
  else
    want_stop=0
  fi
  copy_pool "$srepo" || return 1
  case $sop in
    0)
      git_in "$srepo" checkout -q -b trunk "$adv" || return 1
      git_in "$srepo" merge --no-edit "pr$scommits" >"$LOGS/shape-$sidx.out" 2>&1
      orc=$?
      ptr=MERGE_HEAD
      ;;
    1)
      git_in "$srepo" checkout -q -b work "pr$scommits" || return 1
      git_in "$srepo" rebase "$adv" >"$LOGS/shape-$sidx.out" 2>&1
      orc=$?
      ptr=REBASE_HEAD
      ;;
    2)
      git_in "$srepo" checkout -q -b trunk "$adv" || return 1
      git_in "$srepo" cherry-pick pr1 >"$LOGS/shape-$sidx.out" 2>&1
      orc=$?
      ptr=CHERRY_PICK_HEAD
      ;;
    *)
      git_in "$srepo" checkout -q -b work "pr$scommits" || return 1
      git_in "$srepo" merge --no-edit "$adv" >"$LOGS/shape-$sidx.out" 2>&1
      orc=$?
      ptr=MERGE_HEAD
      ;;
  esac
  observed=match
  if [ "$want_stop" -eq 1 ]; then
    if [ "$orc" -ne 0 ] && check_head_unmerged "$srepo" "$ptr"; then
      observe_conflict_store "$srepo" "$ptr" "shape-$sidx" >/dev/null
    else
      observed="mismatch: exit $orc ${DETAIL:-}"
    fi
  elif [ "$orc" -ne 0 ] || ! check_clean_state "$srepo"; then
    observed="mismatch: exit $orc, expected a clean outcome"
  fi
  SHAPE_SAME=$ssame
  SHAPE_REPAIR=0
  [ "$want_stop" -eq 1 ] && [ "$ssame" -eq 0 ] && SHAPE_REPAIR=1
  SHAPE_MATCH=0
  SHAPE_ENDOK=0
  shape_end_ok=0
  if [ "$observed" = match ]; then
    SHAPE_MATCH=1
    if [ "$want_stop" -eq 0 ] || [ "$ssame" -eq 1 ]; then
      shape_end_ok=1
    elif shape_finish "$sop" "$srepo" "shape$sidx" "$adv"; then
      shape_end_ok=1
    elif [ "$REPAIR_OK" -eq 0 ]; then
      observed="mismatch: the $opname step did not complete after the simulated update commit"
      SHAPE_MATCH=0
    fi
  fi
  if [ "$shape_end_ok" -eq 1 ] && [ "$REPAIR_OK" -eq 1 ]; then
    SHAPE_ENDOK=1
  fi
  SHAPE_LINE=$(printf '%s\tstop=%s\t%s\tendOk=%s' "$desc" "$want_stop" "$observed" "$shape_end_ok")
}

stage_shapes() {
  : >"$LOGS/shapes.tsv"
  idx=1
  while [ "$idx" -le "$CASES" ]; do
    if run_shape "$idx"; then
      printf '%s\n' "$SHAPE_LINE" >>"$LOGS/shapes.tsv"
      SHAPES_MATCH=$((SHAPES_MATCH + SHAPE_MATCH))
      SHAPES_END_OK=$((SHAPES_END_OK + SHAPE_ENDOK))
      SHAPES_REPAIR=$((SHAPES_REPAIR + SHAPE_REPAIR))
      SHAPES_REPAIR_OK=$((SHAPES_REPAIR_OK + SHAPE_REPAIR * SHAPE_ENDOK))
      if [ "$SHAPE_SAME" -eq 1 ]; then
        SHAPES_CONFLICT=$((SHAPES_CONFLICT + 1))
      else
        SHAPES_CLEAN=$((SHAPES_CLEAN + 1))
      fi
    else
      printf 'shape=%s\tfail\tsetup\n' "$idx" >>"$LOGS/shapes.tsv"
    fi
    idx=$((idx + 1))
  done
  if [ "$SHAPES_MATCH" -eq "$CASES" ]; then
    record shapes precondition pass "$SHAPES_MATCH of $CASES random spec-PR shapes behaved as predicted at the git level (seed $SEED, $SHAPES_CLEAN with disjoint modules, $SHAPES_CONFLICT with a same-module code conflict)"
  else
    record shapes precondition fail "$SHAPES_MATCH of $CASES shapes behaved as predicted, see $LOGS/shapes.tsv"
    return
  fi
  if [ "$REPAIR_OK" -eq 0 ]; then
    repair_absent shapes
    return
  fi
  need=$(((CASES * 92 + 99) / 100))
  need_repair=$(((SHAPES_REPAIR * 92 + 99) / 100))
  shapes_detail="$SHAPES_END_OK of $CASES shapes ended clean after the update-branch step (need $need), $SHAPES_REPAIR_OK of the $SHAPES_REPAIR that reached a repair (need $need_repair)"
  if [ "$SHAPES_END_OK" -ge "$need" ] && [ "$SHAPES_REPAIR_OK" -ge "$need_repair" ]; then
    record shapes repair pass "$shapes_detail"
  else
    record shapes repair fail "$shapes_detail"
  fi
}

stage_ops() {
  : >"$LOGS/ops.tsv"
  if [ "$REPAIR_OK" -eq 0 ]; then
    repair_absent merge-runs
    repair_absent rebase-runs
    repair_absent cherry-pick-runs
    return
  fi
  for oidx in 0 1 2; do
    oname=$(shape_op_name "$oidx")
    ook=0
    on=1
    while [ "$on" -le "$RUNS" ]; do
      if run_shape "ops-$oname-$on" "$oidx" && [ "$SHAPE_MATCH" -eq 1 ] && [ "$SHAPE_ENDOK" -eq 1 ]; then
        ook=$((ook + 1))
      fi
      printf '%s\trun=%s\tmatch=%s\tendOk=%s\n' "$oname" "$on" "$SHAPE_MATCH" "$SHAPE_ENDOK" >>"$LOGS/ops.tsv"
      on=$((on + 1))
    done
    case $oidx in
      0) OPS_MERGE=$ook ;;
      1) OPS_REBASE=$ook ;;
      *) OPS_PICK=$ook ;;
    esac
    if [ "$ook" -eq "$RUNS" ]; then
      record "$oname-runs" repair pass "$ook of $RUNS git $oname runs stopped on $HEAD_PATH and, after napl merge --repair-head, ended with fsck exit 0 and a two-parent HEAD in a fresh clone"
    else
      record "$oname-runs" repair fail "$ook of $RUNS git $oname runs ended with fsck exit 0 and a two-parent HEAD in a fresh clone, see $LOGS/ops.tsv"
    fi
  done
}

resolve_rev() {
  if [ -n "$NAPL_REV_ARG" ]; then
    printf '%s' "$NAPL_REV_ARG"
    return
  fi
  if [[ ${NAPL_REV-} =~ ^[0-9a-f]{7,40}$ ]]; then
    printf '%s' "$NAPL_REV"
    return
  fi
  suffix=${NAPL##*/napl-}
  if [ "$suffix" != "$NAPL" ] && printf '%s' "$suffix" | grep -Eq '^[0-9a-f]{7,40}$'; then
    full=$("$GIT" -C "$ROOT" rev-parse --verify --quiet "$suffix^{commit}" 2>/dev/null)
    printf '%s' "${full:-$suffix}"
  fi
}

emit_summary() {
  esstatus=$1
  esreason=$2
  escode=$3
  rev=$(resolve_rev)
  if [ -n "$rev" ]; then
    revjson="\"$(json_str "$rev")\""
  else
    revjson=null
  fi
  if [ -n "$esreason" ]; then
    reasonjson="\"$(json_str "$esreason")\""
  else
    reasonjson=null
  fi
  need=$(((CASES * 92 + 99) / 100))
  printf '{"v":1,"rig":"V-14","status":"%s","reason":%s,"metrics":{"preconditionPass":%s,"preconditionFail":%s,"preconditionCannotDecide":%s,"repairPass":%s,"repairFail":%s,"repairCannotDecide":%s,"goldenCases":%s,"goldenValid":%s,"shapes":%s,"shapesAsPredicted":%s,"shapesEndedClean":%s,"shapesRepaired":%s,"shapesRepairedClean":%s,"rebaseMergeStops":%s,"conflictRunsObserved":%s,"conflictRunsWithPackPathsUnmerged":%s,"conflictRunsWithMangledPacks":%s,"conflictRunsTheirsSnapshotUnreadable":%s,"mergeRenamesOffKeepsPacksIntact":%s,"fsckDetectsOmittedHead":%s,"repairSupported":%s,"precommitSupported":%s,"opRuns":%s,"mergeRunsOk":%s,"rebaseRunsOk":%s,"cherryPickRunsOk":%s,"stagingLayerACaught":%s,"stagingLayerBCaught":%s,"stagingLayerCCaught":%s,"stagingLayerBWholeStoreAccepted":%s,"gitVersion":"%s","legsNotRun":%s},"thresholds":{"goldenCases":40,"shapesAsPredictedMin":%s,"repairedShapesCleanMinPercent":92,"stagingLayers":3,"stagingRuns":20,"opRunsPerOperation":%s,"corruptStoresMax":0,"rebaseMergeRecorded":"SUPPORTED|OFF","tier":"%s"},"sut":{"bin":"%s","rev":%s},"seed":%s}\n' \
    "$esstatus" "$reasonjson" \
    "$(count_parts precondition pass)" "$(count_parts precondition fail)" "$(count_parts precondition cannot-decide)" \
    "$(count_parts repair pass)" "$(count_parts repair fail)" "$(count_parts repair cannot-decide)" \
    "$GOLDEN_TOTAL" "$GOLDEN_VALID" "$CASES" "$SHAPES_MATCH" "$SHAPES_END_OK" "$SHAPES_REPAIR" "$SHAPES_REPAIR_OK" "$RM_STOPS" "$OBS_RUNS" "$OBS_PACK_CONFLICTS" "$OBS_MANGLED" "$OBS_THEIRS_UNREADABLE" "$RENAMES_OFF_CONTROL" "$FSCK_DETECTS_OMISSION" "$REPAIR_OK" "$PRECOMMIT_OK" "$RUNS" "$OPS_MERGE" "$OPS_REBASE" "$OPS_PICK" "$STAGE_A" "$STAGE_B" "$STAGE_C" "$STAGE_B_CONTROL" "$(json_str "$("$GIT" --version | sed 's/^git version //')")" "$(legs_not_run)" \
    "$need" "$RUNS" "$TIER" "$(json_str "$NAPL")" "$revjson" "$SEED"
  exit "$escode"
}

main() {
  if [ "$SELF_TEST" -eq 1 ]; then
    self_test
  fi
  if [ -e "$RUN" ] && [ ! -f "$RUN/.git-merge-rig" ]; then
    usage_error "refusing to clear $RUN: it is not a directory this rig created"
  fi
  rm -rf "$RUN"
  mkdir -p "$LOGS" "$RUN/cand" "$RUN/clones" || usage_error "cannot create $RUN"
  : >"$RUN/.git-merge-rig"
  : >"$STAGES"
  isolate_home || usage_error "cannot create $RUN/home"
  detect_suts
  printf 'git=%s\n' "$("$GIT" --version)"
  printf 'napl=%s repair-head=%s precommit=%s\n' "$NAPL" "$REPAIR_OK" "$PRECOMMIT_OK"
  printf 'work=%s seed=%s cases=%s runs=%s merge-renames=%s tier=%s\n' "$RUN" "$SEED" "$CASES" "$RUNS" "$MERGE_RENAMES" "$TIER"
  if [ "$PROBE_ONLY" -eq 1 ]; then
    exit 0
  fi
  blocker=$(tier_blocker "$TIER")
  if [ -n "$blocker" ]; then
    record tier precondition cannot-decide "$blocker: the $TIER leg cannot run with this host and git"
    emit_summary cannot-decide "$blocker" 3
  fi
  if ! build_pool; then
    record pool precondition cannot-decide "infra: could not build the scratch repository with this napl binary, see $LOGS/add.out and $LOGS/commit.out"
    emit_summary cannot-decide 'infra:pool' 3
  fi
  stage_golden
  stage_merge
  stage_binary_control
  stage_rebase
  stage_cherry_pick
  stage_update_branch update-squash squash
  stage_update_branch update-noff no-ff
  stage_rebase_merge
  if [ "$MERGE_RENAMES" = default ]; then
    stage_renames_off_control
  fi
  stage_staging
  stage_shapes
  stage_ops
  printf 'rebase-merge=%s\n' "$REBASE_OUTCOME"
  failed=$(awk -F'\t' '$3 == "fail" { print $1 ":" $2; exit }' "$STAGES")
  if [ -n "$failed" ]; then
    emit_summary fail "failed:$failed" 1
  fi
  undecided=$(awk -F'\t' '$3 == "cannot-decide" { print $4; exit }' "$STAGES")
  if [ -n "$undecided" ]; then
    case $undecided in
      tool-absent:*) emit_summary cannot-decide "$undecided" 3 ;;
      *) emit_summary cannot-decide sut-absent 3 ;;
    esac
  fi
  if [ "$CASES" -lt 100 ] || [ "$RUNS" -lt 50 ] || [ "$MERGE_RENAMES" != default ]; then
    emit_summary cannot-decide "partial-run: cases=$CASES runs=$RUNS merge-renames=$MERGE_RENAMES, the row needs 100, 50 and default" 3
  fi
  emit_summary pass "" 0
}

main
