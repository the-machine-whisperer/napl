#!/usr/bin/env bash
set -u

rig='V-30'
root="$(cd "$(dirname "$0")/../.." && pwd)"
workflow_dir="${root}/.github/workflows"
host_triple='x86_64-unknown-linux-gnu'
all_targets='aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu x86_64-pc-windows-msvc'
linux_targets='x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu'
build_jobs='darwin-arm64 darwin-x64 linux-x64-gnu linux-arm64-gnu win32-x64'
npm_packages='napl-lang binary-darwin-arm64 binary-darwin-x64 binary-linux-arm64-gnu binary-linux-x64-gnu binary-win32-x64'
publish_guard="\${{ startsWith(github.ref, 'refs/tags/v') && (github.event_name == 'push' || (github.event_name == 'workflow_dispatch' && format('{0}', inputs.dry_run) == 'false')) }}"
concurrency_group="\${{ github.workflow }}-\${{ github.ref }}-\${{ (github.event_name == 'push' || format('{0}', inputs.dry_run) == 'false') && 'release' || 'dry-run' }}"
concurrency_cancel='false'
gh_repo_env="\${{ github.repository }}"
release_tag_glob='v*'
non_publishing_jobs='version build attest'
write_scopes_by_job='attest:id-token,attestations publish-npm:id-token github-release:contents'
unguarded_write_job_actions='attest:actions/download-artifact,actions/attest-build-provenance'
shipped_binaries='napl napl-sync'
cargo_build_command="cargo build --release --locked -p napl -p napl-sync --target \${{ matrix.target }}"
cross_build_command="cross build --release --locked -p napl -p napl-sync --target \${{ matrix.target }}"
local_build_command="cargo build --release --locked -p napl -p napl-sync --target ${host_triple}"
provider_pattern='api\.anthropic\.com|api\.openai\.com|(ANTHROPIC|OPENAI|GEMINI)_'
proxy_name='napl-usage-proxy'
skipped_line='skipped: no Apple credentials'
pin_command='bash scripts/verify/release-dryrun.sh --pin-workspace-deps npm/napl-lang'
pin_job='publish-npm'

metrics=''
failures=''
out=''
sut_bin=''
sut_rev=''

usage() {
  printf '%s\n' \
    'usage: release-dryrun.sh --self-test [--out <dir>]' \
    '       release-dryrun.sh --local [--out <dir>]' \
    '       release-dryrun.sh --dispatch <ref> --repo <owner/name> --plan [--out <dir>]' \
    '       release-dryrun.sh --dispatch <ref> --repo <owner/name> --sha <40-hex> [--out <dir>]' \
    '       release-dryrun.sh --scan <path>...' \
    '       release-dryrun.sh --pin-workspace-deps <package-dir>' \
    '' \
    '--self-test  static guard on .github/workflows/release.yml and npm/, mutation tests that prove the guard can' \
    '             fail, and planted-literal tests of the byte scan, the proxy-name check, the help check and the' \
    '             workspace-protocol pin. It runs the staging, signing and package-placing steps of release.yml' \
    '             in a sandbox with stand-in tools.' \
    '--local      Linux x86-64 only: the release build of napl and napl-sync, the release content check, the' \
    '             workspace-protocol pin and npm pack --dry-run for every package under npm/, both npm commands' \
    '             started from packed tarballs, install.sh from the local assets, napl --version, napl init.' \
    '--dispatch   with --plan, at approval time: resolves <ref> in <owner/name> to a commit SHA, checks the static' \
    '             guard of release.yml read at that SHA, prints the SHA and the exact approved command, and' \
    '             dispatches nothing. With --sha, the approved command: requires <ref> to still resolve to that' \
    '             SHA, checks the static guard at that SHA, dispatches release.yml with <ref> (the branch or tag' \
    '             name, which is what GitHub accepts) as the ref and dry_run=true, requires the run it started' \
    '             to be on that SHA and stops there if it is not, waits, checks the jobs, downloads the assets,' \
    '             verifies their attestations against <owner/name> and repeats the --local checks on them.' \
    '             <owner/name> must be the repository the origin remote points at.' \
    '--scan       the release content check on files: no provider endpoint or credential name in their bytes' \
    '             and no file named napl-usage-proxy.' \
    '--pin-workspace-deps  rewrites every workspace: dependency specifier in <package-dir>/package.json to the' \
    '             concrete version of the sibling package it names, as pnpm does at pack time. It edits that' \
    '             copy in place, so it runs only on a staging copy or a CI checkout, never on a committed tree.' \
    '' \
    'The last line of standard output is the rig summary line (scripts/verify/README.md).' \
    'Exit 0 pass, 1 fail, 2 usage error, 3 cannot-decide.' >&2
  exit 2
}

note() {
  printf 'release-dryrun: %s\n' "$*" >&2
}

json_string() {
  printf '"%s"' "$(printf '%s' "$1" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g')"
}

record() {
  metrics="${metrics}${metrics:+,}\"$1\":\"$2\""
  if [ "$2" != 'pass' ]; then
    failures="${failures}${failures:+,}$1"
    note "FAIL $1${3:+: $3}"
  else
    note "pass $1"
  fi
}

check() {
  if [ "$2" -eq 0 ]; then record "$1" pass; else record "$1" fail "${3:-}"; fi
}

measure() {
  metrics="${metrics}${metrics:+,}\"$1\":$2"
}

emit() {
  status="$1"
  reason="$2"
  thresholds="$3"
  bin_json='null'
  rev_json='null'
  if [ -n "${sut_bin}" ]; then bin_json="$(json_string "${sut_bin}")"; fi
  if [ -n "${sut_rev}" ]; then rev_json="$(json_string "${sut_rev}")"; fi
  reason_json='null'
  if [ -n "${reason}" ]; then reason_json="$(json_string "${reason}")"; fi
  printf '{"v":1,"rig":"%s","status":"%s","reason":%s,"metrics":{%s},"thresholds":{%s},"sut":{"bin":%s,"rev":%s},"seed":null}\n' \
    "${rig}" "${status}" "${reason_json}" "${metrics}" "${thresholds}" "${bin_json}" "${rev_json}"
  case "${status}" in
    pass) exit 0 ;;
    fail) exit 1 ;;
    *) exit 3 ;;
  esac
}

finish() {
  if [ -z "${failures}" ]; then
    emit pass '' "$1"
  fi
  emit fail "failed:${failures}" "$1"
}

cannot_decide() {
  note "CANNOT-DECIDE $1"
  emit cannot-decide "$1" "$2"
}

require_tools() {
  for tool in "$@"; do
    if ! command -v "${tool}" >/dev/null 2>&1; then
      cannot_decide "tool-absent:${tool}" ''
    fi
  done
}

local_rev() {
  git -C "${root}" rev-parse HEAD 2>/dev/null || true
}

prepare_out() {
  if [ -z "${out}" ]; then
    out="${root}/target/release-dryrun/$1"
  fi
  mkdir -p "${out}"
  out="$(cd "${out}" && pwd)"
  case "${out}" in
    / | "${HOME}" | "${root}") note "refusing --out ${out}"; exit 2 ;;
  esac
  mkdir -p "${out}/logs"
}

workflow_facts() {
  awk \
    -v guard="${publish_guard}" \
    -v nonpub="${non_publishing_jobs}" \
    -v wmap="${write_scopes_by_job}" \
    -v amap="${unguarded_write_job_actions}" \
    -v want_group="${concurrency_group}" \
    -v want_cancel="${concurrency_cancel}" \
    -v want_ghrepo="${gh_repo_env}" \
    -v want_tag="${release_tag_glob}" \
    -v want_pin="${pin_command}" \
    -v pin_job="${pin_job}" '
    function indent(s) { match(s, /^ */); return RLENGTH }
    function trim(s) { sub(/^[[:space:]]+/, "", s); sub(/[[:space:]]+$/, "", s); return s }
    function bad(category, message) { printf "BAD\037%s\037%s\n", category, message }
    function unquote(s) {
      s = trim(s)
      if (length(s) >= 2 && ((substr(s, 1, 1) == dq && substr(s, length(s), 1) == dq) || (substr(s, 1, 1) == sq && substr(s, length(s), 1) == sq))) {
        s = substr(s, 2, length(s) - 2)
      }
      return s
    }
    function keyof(s,   k) { k = s; sub(/^-[[:space:]]+/, "", k); sub(/:.*$/, "", k); return unquote(k) }
    function valof(s,   v) {
      if (!match(s, /:([[:space:]]|$)/)) return ""
      v = substr(s, RSTART + RLENGTH)
      sub(/[[:space:]]+#.*$/, "", v)
      return trim(v)
    }
    function skip_key(s,   k) { k = keyof(s); return (k == "name" || k == "description") }
    function norm_cmd(t) {
      t = tolower(t)
      gsub(exprre, "x", t)
      gsub("[" sq dq "]", "", t)
      gsub(/\\\n[ \t]*/, " ", t)
      gsub(/\n/, " ; ", t)
      gsub(/[ \t]+/, " ", t)
      return t
    }
    function publish_form(t,   n) {
      n = norm_cmd(t)
      if (n ~ re_pkg) return "package publish"
      if (n ~ re_gh_release) return "gh release"
      if (n ~ re_gh_api) return "gh api releases"
      if (n ~ re_tool) return "release tool"
      if (n ~ re_api) return "release api call"
      return ""
    }
    function host_form(t) { return (norm_cmd(t) ~ re_host ? "publish endpoint" : "") }
    function has_gh(t) { return (norm_cmd(t) ~ re_gh) }
    function action_form(u,   a) {
      a = tolower(u)
      sub(/@.*$/, "", a)
      if (match(a, /publish|release|deploy|changesets|build-push|pypi|crates-io|gh-pages|wrangler|semantic/)) return substr(a, RSTART, RLENGTH)
      return ""
    }
    function secret_names(t,   out, rest, hit, nm) {
      t = tolower(t)
      out = ""
      while (match(t, /(^|[^[:alnum:]_])secrets[[:space:]]*(\.[a-z0-9_*]|[,)}[])/)) {
        hit = substr(t, RSTART, RLENGTH)
        rest = substr(t, RSTART + RLENGTH)
        sub(/^.*secrets[[:space:]]*/, "", hit)
        nm = "*"
        if (substr(hit, 1, 1) == ".") {
          nm = substr(hit, 2)
          if (nm != "*" && match(rest, /^[a-z0-9_]+/)) nm = nm substr(rest, 1, RLENGTH)
        } else if (hit == "[") {
          if (match(rest, "^[[:space:]]*[" sq dq "]?[a-z0-9_]+")) {
            nm = substr(rest, 1, RLENGTH)
            sub("^[[:space:]]*[" sq dq "]?", "", nm)
          }
        }
        out = out " " toupper(nm)
        t = rest
      }
      return out
    }
    function has_npm_cred(t) {
      t = tolower(t)
      return (index(t, "npm_token") > 0 || index(t, "node_auth_token") > 0 || index(t, "_authtoken") > 0)
    }
    function anchor_in(s,   t) {
      t = s
      if (t ~ /^(-[[:space:]]+)?run:[[:space:]]/) {
        sub(/^(-[[:space:]]+)?run:[[:space:]]*/, "", t)
        return (t ~ /^[&*][^[:space:]&*]/)
      }
      gsub(/"[^"]*"/, "", t)
      gsub(sqre, "", t)
      gsub(exprre, "", t)
      sub(/[[:space:]]#.*$/, "", t)
      return (t ~ /(^|[[:space:][{,])[&*][^[:space:]&*]/)
    }
    function check_bs(txt, kind,   v) {
      v = valof(txt)
      bs_run = 0
      if (v ~ /^[|>][+-]?[0-9]*$/ || v ~ /^[|>][0-9]*[+-]?$/) { bs_active = 1; bs_ind = kind }
    }
    function scan_nonstep(t, where, skipscan,   names, f) {
      if (skipscan) return
      names = secret_names(t)
      if (names != "") bad("guard", where " references secrets (" trim(names) ") outside a step: " t)
      if (has_npm_cred(t)) bad("guard", where " names an npm credential outside a step: " t)
      f = publish_form(t)
      if (f != "") bad("guard", where " holds a " f " command outside any step: " t)
    }
    function account(t, skipscan) {
      if (step_open) {
        if (!skipscan) {
          step_text = step_text "\n" t
          step_scan = step_scan "\n" t
        }
        return
      }
      scan_nonstep(t, (job == "" ? "workflow" : "job " job), skipscan)
    }
    function eval_perms(owner, inline, kids,   items, n, arr, i, p, scope, level) {
      items = ""
      if (inline == "{}" || inline == "") {
        n = split(kids, arr, "\n")
        for (i = 1; i <= n; i++) if (arr[i] != "") items = items "\n" arr[i]
      } else if (inline ~ /^[{].*[}]$/) {
        if (trim(kids) != "") bad("guard", owner " permissions mixes a flow map with child lines")
        p = substr(inline, 2, length(inline) - 2)
        n = split(p, arr, ",")
        for (i = 1; i <= n; i++) if (trim(arr[i]) != "") items = items "\n" trim(arr[i])
      } else {
        bad("guard", owner " permissions is the scalar " inline " (write-all and read-all are refused)")
        return
      }
      n = split(items, arr, "\n")
      for (i = 1; i <= n; i++) {
        if (arr[i] == "") continue
        scope = keyof(arr[i]); level = unquote(valof(arr[i]))
        if (level != "read" && level != "write" && level != "none") {
          bad("guard", owner " permissions " scope " has the unsupported level " level)
        } else if (level == "write" && index(ws[owner], "," scope ",") == 0) {
          bad("guard", owner " grants " scope ": write, which is not on the write-scope map (" wmap ")")
        }
      }
    }
    function flush_step(   label, names, n, arr, i, nm, need, pf, af, act) {
      if (!step_open) return
      step_open = 0
      label = "step " sq step_name sq " in job " sq job sq
      pf = publish_form(step_scan)
      if (pf == "") pf = host_form(step_run)
      af = action_form(step_uses)
      need = (pf != "" || af != "")
      names = secret_names(step_text)
      n = split(names, arr, " ")
      for (i = 1; i <= n; i++) {
        nm = arr[i]
        if (nm ~ /^APPLE_[A-Z0-9_]+$/) continue
        if (nm == "NPM_TOKEN") { need = 1; continue }
        bad("guard", label " references the secret " nm ", which is not on the secret allowlist (APPLE_* and NPM_TOKEN)")
      }
      if (has_npm_cred(step_text)) need = 1
      if (job in wa) {
        act = tolower(step_uses)
        sub(/@.*$/, "", act)
        if (trim(step_run) != "" || act == "" || index(wa[job], "," act ",") == 0) {
          bad("guard", label " is outside the action allowlist of job " job ", which holds write scopes without the dry_run guard (" amap ")")
        }
      }
      pend_n++
      pend_label[pend_n] = label
      pend_need[pend_n] = need
      pend_if[pend_n] = step_if
      pend_hasif[pend_n] = ("if" in step_keys)
      pend_coe[pend_n] = (("continue-on-error" in step_keys) ? step_coe : "false")
      pend_pin[pend_n] = (trim(step_run) == want_pin)
      pend_form[pend_n] = (pf != "" ? pf : (af != "" ? "publish action " af : "npm credential"))
      pend_gh[pend_n] = (has_gh(step_scan) && !step_gh_repo)
    }
    function check_pin_job(   i, pins, pin_at, first_at) {
      pins = 0; pin_at = 0; first_at = 0
      for (i = 1; i <= pend_n; i++) {
        if (pend_pin[i]) { pins++; if (pin_at == 0) pin_at = i }
        if (pend_need[i] && first_at == 0) first_at = i
      }
      if (pins != 1) bad("pin", "job " job " must run the pin command (" want_pin ") in exactly one step, found " pins)
      if (first_at == 0) bad("pin", "job " job " has no publishing step, so the pin order check would be vacuous")
      if (pins == 1 && first_at > 0 && pin_at >= first_at) {
        bad("pin", "the pin step (step " pin_at ") does not come before the first publishing step (step " first_at ": " pend_label[first_at] ")")
      }
      if (pin_at > 0) {
        if (pend_hasif[pin_at]) bad("pin", pend_label[pin_at] " is conditional, if: " pend_if[pin_at])
        if (pend_coe[pin_at] != "false") bad("pin", pend_label[pin_at] " sets continue-on-error: " pend_coe[pin_at] ", so a failed pin would not stop the job")
      }
      for (i = 1; i <= pend_n; i++) {
        if (pend_need[i] && tolower(pend_if[i]) ~ /(always|failure|cancelled)[[:space:]]*[(]/) {
          bad("pin", pend_label[i] " publishes under a status function in its if: " pend_if[i] ", so it can run after a failed pin")
        }
      }
    }
    function flush_job(   i, shown, job_publishes) {
      if (job == "") return
      shown = (job_if == "" ? "<none>" : job_if)
      if (!(job in np) && job_if != guard) {
        bad("guard", "job " job " is not on the non-publishing allowlist (" nonpub ") and lacks the exact dry_run guard on the job: if: " shown)
      }
      for (i = 1; i <= pend_n; i++) {
        if (pend_need[i]) {
          publishing++
          if (pend_if[i] != guard) {
            bad("guard", pend_label[i] " publishes (" pend_form[i] ") without the dry_run guard on the step: if: " (pend_if[i] == "" ? "<none>" : pend_if[i]))
          }
          if (job_if != guard) bad("guard", "job " job " holds a publishing step and lacks the dry_run guard on the job: if: " shown)
        }
        if (pend_gh[i] && !job_gh_repo) bad("structure", pend_label[i] " runs gh without GH_REPO: " want_ghrepo)
      }
      job_publishes = 0
      for (i = 1; i <= pend_n; i++) if (pend_need[i]) job_publishes = 1
      for (i = 1; i <= pend_n; i++) {
        if ((job == pin_job || job_publishes) && pend_coe[i] != "false") {
          bad("guard", pend_label[i] " sets continue-on-error: " pend_coe[i] " in a job that publishes, so a failed step would not stop the job")
        }
      }
      if (job == pin_job) check_pin_job()
      eval_perms(job, perm_inline, perm_kids)
      job = ""
      pend_n = 0
    }
    function on_line(ind, line,   k, v) {
      if (ind == 2) {
        if (line ~ /^-/) { bad("structure", "on: holds a sequence at line " NR ": " line); return }
        k = keyof(line)
        on_key_n[k]++
        on_cur = k
        on_sub = ""
        if (k == "push" && valof(line) != "") bad("structure", "the push trigger must be a block mapping: " line)
      } else if (on_cur == "push") {
        if (ind == 4) {
          k = keyof(line)
          on_sub = k
          if (k != "tags") bad("structure", "the push trigger may filter only by tags, found: " line)
          else if (valof(line) != "") bad("structure", "the push tags filter must be a block sequence: " line)
        } else if (on_sub == "tags" && line ~ /^-[[:space:]]/) {
          v = substr(line, 2)
          sub(/[[:space:]]+#.*$/, "", v)
          tag_n++
          tag_val = unquote(v)
        } else {
          bad("structure", "unsupported line under the push trigger: " line)
        }
      }
    }
    function conc_line(ind, line,   k) {
      if (ind != 2 || line ~ /^-/) { bad("structure", "unsupported line under concurrency: " line); return }
      k = keyof(line)
      if (k == "group") { conc_group_n++; conc_group = valof(line) }
      else if (k == "cancel-in-progress") { conc_cancel_n++; conc_cancel = valof(line) }
      else bad("structure", "unsupported concurrency key " k)
    }
    function toplevel(line,   v) {
      flush_step()
      flush_job()
      top = keyof(line)
      v = valof(line)
      job = ""
      in_steps = 0
      if (topseen[top]++) bad("guard", "duplicate top-level key " top)
      if (top == "on") {
        on_seen++
        if (v != "") bad("structure", "on: must be a block mapping: " line)
      } else if (top == "permissions") {
        if (v != "{}") bad("guard", "workflow-level permissions must be exactly {}: " line)
      } else if (top == "concurrency") {
        conc_seen++
        if (v != "") bad("structure", "concurrency must be a block mapping: " line)
      } else if (top == "jobs") {
        jobs_seen++
      }
      account(line, top == "name" || top == "run-name" || top == "description")
      check_bs(line, 0)
    }
    function other_top(ind, line) {
      if (top == "permissions") bad("guard", "workflow-level permissions must be exactly {}: " line)
      else if (top == "on") on_line(ind, line)
      else if (top == "concurrency") conc_line(ind, line)
      account(line, skip_key(line))
      check_bs(line, ind)
    }
    function step_line(txt, kind,   k, v) {
      if (txt == "") return
      if (kind == step_kind) {
        k = keyof(txt)
        v = valof(txt)
        step_key = k
        if (step_keys[k]++) bad("guard", "step " sq step_name sq " in job " sq job sq " repeats the key " k)
        if (k == "name") {
          step_name = v
          account(txt, 1)
        } else {
          account(txt, 0)
          if (k == "if") step_if = v
          else if (k == "continue-on-error") step_coe = v
          else if (k == "uses") step_uses = unquote(v)
          else if (k == "run") step_run = step_run "\n" v
        }
      } else {
        account(txt, 0)
        if (step_key == "env" && txt == "GH_REPO: " want_ghrepo) step_gh_repo = 1
      }
      check_bs(txt, kind)
      if (bs_active && kind == step_kind && step_key == "run") bs_run = 1
    }
    function steps_line(ind, line,   rest, plen) {
      if (item_ind < 0) {
        if (line !~ /^-([[:space:]]|$)/) { bad("guard", "steps must be a block sequence at line " NR ": " line); return }
        item_ind = ind
      }
      if (ind == item_ind && line ~ /^-([[:space:]]|$)/) {
        flush_step()
        step_open = 1; step_text = ""; step_scan = ""; step_run = ""; step_name = ""; step_if = ""; step_coe = ""; step_uses = ""; step_key = ""; step_gh_repo = 0
        split("", step_keys)
        match(line, /^-[[:space:]]*/)
        plen = RLENGTH
        rest = substr(line, plen + 1)
        step_kind = ind + plen
        step_line(rest, step_kind)
        return
      }
      if (!step_open) { bad("guard", "step content outside a step item at line " NR ": " line); return }
      step_line(line, ind)
    }
    function jobs_line(ind, line,   v) {
      if (ind < 2) { bad("guard", "unsupported indentation under jobs at line " NR ": " line); return }
      if (ind == 2) {
        flush_step()
        flush_job()
        in_steps = 0
        job_key = ""
        if (line !~ /^[A-Za-z0-9_-]+:[[:space:]]*$/) {
          bad("guard", "a job is not a plain block mapping key at line " NR ": " line)
          job = "(unparsed)"
        } else {
          job = keyof(line)
        }
        if (jobseen[job]++) bad("guard", "duplicate job " job)
        job_if = ""; job_gh_repo = 0; perm_inline = ""; perm_kids = ""; pend_n = 0
        return
      }
      if (job == "") { bad("guard", "unsupported layout under jobs at line " NR ": " line); return }
      if (ind == 4) {
        flush_step()
        in_steps = 0
        if (line ~ /^-/) { bad("guard", "a sequence at the job key indent is unsupported at line " NR ": " line); return }
        job_key = keyof(line)
        v = valof(line)
        if (jobkeys[job, job_key]++) bad("guard", "job " job " repeats the key " job_key)
        if (job_key == "if") job_if = v
        else if (job_key == "uses") bad("guard", "job " job " calls a reusable workflow (uses): " v)
        else if (job_key == "secrets") bad("guard", "job " job " passes secrets to a called workflow: " v)
        else if (job_key == "with" || job_key == "concurrency") bad("guard", "job " job " sets " job_key ", which is not supported")
        else if (job_key == "permissions") perm_inline = v
        else if (job_key == "steps") {
          in_steps = 1
          item_ind = -1
          if (v != "") bad("guard", "job " job ": steps must be a block sequence: " line)
        }
        account(line, skip_key(line))
        check_bs(line, 4)
        return
      }
      if (job_key == "") { bad("guard", "unsupported layout before any job key at line " NR ": " line); return }
      if (in_steps) { steps_line(ind, line); return }
      if (job_key == "permissions") perm_kids = perm_kids "\n" line
      if (job_key == "env" && line == "GH_REPO: " want_ghrepo) job_gh_repo = 1
      account(line, skip_key(line))
      check_bs(line, ind)
    }
    BEGIN {
      sq = "\047"; dq = "\042"
      sqre = sq "[^" sq "]*" sq
      exprre = "[$][{][{]([^}" sq "]|" sq "[^" sq "]*" sq ")*[}][}]"
      bnd = "(^|[^[:alnum:]_.-])"
      re_pkg = bnd "(npm|pnpm|yarn|npx|bunx?|changesets?|lerna|cargo|vsce|ovsx|twine)[[:space:]]+([^;&|]*[[:space:]" sq dq "])?(publish|upload)([^[:alnum:]_-]|$)"
      re_gh_release = bnd "gh[[:space:]]+([^;&|]*[[:space:]])?release([^[:alnum:]_-]|$)"
      re_gh_api = bnd "gh[[:space:]]+api[^;&|]*release"
      re_tool = bnd "(semantic-release|release-it)([^[:alnum:]_-]|$)"
      re_api = "create_?release|upload_?release_?asset"
      re_host = "registry[.]npmjs[.]org|uploads[.]github[.]com|api[.]github[.]com/repos/[^[:space:]]*/releases|upload[.]pypi[.]org"
      re_gh = bnd "gh[[:space:]]"
      n = split(nonpub, parts, " ")
      for (i = 1; i <= n; i++) np[parts[i]] = 1
      n = split(wmap, parts, " ")
      for (i = 1; i <= n; i++) { split(parts[i], kv, ":"); ws[kv[1]] = "," kv[2] "," }
      n = split(amap, parts, " ")
      for (i = 1; i <= n; i++) { split(parts[i], kv, ":"); wa[kv[1]] = "," kv[2] "," }
      job = ""; top = ""; step_open = 0; bs_active = 0; publishing = 0; pend_n = 0
    }
    /^[[:space:]]*$/ { next }
    {
      ind = indent($0)
      if (bs_active) {
        if (ind > bs_ind) {
          account(trim($0), 0)
          if (bs_run && step_open) step_run = step_run "\n" trim($0)
          next
        }
        bs_active = 0
      }
      line = trim($0)
      if (line ~ /^#/) next
      if (anchor_in(line)) bad("guard", "YAML anchor or alias at line " NR ": " line)
      if (ind == 0) toplevel(line)
      else if (top != "jobs") other_top(ind, line)
      else jobs_line(ind, line)
    }
    END {
      flush_step()
      flush_job()
      if (!jobs_seen) bad("guard", "no jobs: block found")
      if (!("permissions" in topseen)) bad("guard", "workflow-level permissions: {} is missing, so jobs would inherit the repository default token scopes")
      if (publishing == 0) bad("guard", "no publishing step found: the guard check would be vacuous")
      if (!(pin_job in jobseen)) bad("pin", "no " pin_job " job found: nothing orders the workspace-protocol pin before a publish")
      if (!on_seen) bad("structure", "no on: block found")
      for (k in on_key_n) {
        if (k != "push" && k != "workflow_dispatch") bad("structure", "the trigger " k " is not allowed: only push of tags " want_tag " and workflow_dispatch")
        if (on_key_n[k] > 1) bad("structure", "the trigger " k " is repeated")
      }
      if (!("push" in on_key_n) || !("workflow_dispatch" in on_key_n)) bad("structure", "on: must hold exactly push and workflow_dispatch")
      if (tag_n != 1 || tag_val != want_tag) bad("structure", "push must filter tags to exactly " want_tag " (found " tag_n ", last " tag_val ")")
      if (!conc_seen) bad("structure", "no concurrency block found")
      if (conc_group_n != 1 || conc_group != want_group) bad("structure", "the concurrency group is not the release versus dry-run keyed group: " conc_group)
      if (conc_cancel_n != 1 || conc_cancel != want_cancel) bad("structure", "concurrency cancel-in-progress must be " want_cancel ", found: " conc_cancel)
      printf "PUBLISHING\037%d\n", publishing
      printf "DONE\037%d\n", NR
    }
  ' "$1"
}

facts_check() {
  category="$1"
  facts="$(workflow_facts "$2")"
  separator="$(printf '\037')"
  bad=0
  done_seen=0
  guarded_steps=0
  while IFS="${separator}" read -r kind field message; do
    case "${kind}" in
      BAD)
        if [ "${field}" = "${category}" ]; then
          note "${message}"
          bad=$((bad + 1))
        fi
        ;;
      PUBLISHING) guarded_steps="${field}" ;;
      DONE) done_seen=1 ;;
    esac
  done <<EOF
${facts}
EOF
  if [ "${done_seen}" -ne 1 ]; then
    note "the workflow parser produced no result for $2"
    bad=$((bad + 1))
  fi
  [ "${bad}" -eq 0 ]
}

check_guards() {
  facts_check guard "$1"
}

check_structure() {
  facts_check structure "$1"
}

check_dispatch_default() {
  result="$(awk '
    function indent(s) { match(s, /^ */); return RLENGTH }
    /^[^[:space:]]/ { top = $0 }
    { ind = indent($0); line = $0; sub(/^ */, "", line) }
    line == "" { next }
    in_dr && ind <= dr { in_dr = 0 }
    in_wd && ind <= wd { in_wd = 0 }
    top ~ /^"?on"?:/ && line ~ /^workflow_dispatch:/ { wd = ind; in_wd = 1; next }
    in_wd && line ~ /^dry_run:[[:space:]]*$/ { dr = ind; in_dr = 1; found++; next }
    in_dr && line ~ /^default:/ { d = line; sub(/^default:[[:space:]]*/, "", d); defaults++ }
    in_dr && line ~ /^type:/ { t = line; sub(/^type:[[:space:]]*/, "", t) }
    END { printf "%d %s %s %d\n", found, t, d, defaults }
  ' "$1")"
  if [ "${result}" != '1 boolean true 1' ]; then
    note "workflow_dispatch input dry_run is not a single boolean defaulting to true (found, type, default, defaults: ${result})"
    return 1
  fi
}

check_build_commands() {
  file="$1"
  bad=0
  count=0
  tab="$(printf '\t')"
  while IFS= read -r line; do
    [ -n "${line}" ] || continue
    count=$((count + 1))
    command="$(printf '%s' "${line}" | sed -e 's/^[[:space:]]*run:[[:space:]]*//' -e 's/[[:space:]]*$//')"
    if [ "${command}" != "${cargo_build_command}" ] && [ "${command}" != "${cross_build_command}" ]; then
      note "build command is not the default-feature napl build: ${command}"
      bad=$((bad + 1))
    fi
  done <<EOF
$(grep -E '(cargo|cross)[[:space:]]+build' "${file}" | tr -d "${tab}")
EOF
  if [ "${count}" -eq 0 ]; then
    note "no build command found in ${file}"
    bad=$((bad + 1))
  fi
  [ "${bad}" -eq 0 ]
}

check_legacy() {
  hits="$(grep -rnE 'working-directory: rust|napl-cli' "$1" || true)"
  if [ -n "${hits}" ]; then
    note "legacy rust/ or napl-cli reference: ${hits}"
    return 1
  fi
}

check_pins() {
  hits="$(grep -rn 'uses:' "$1" | grep -vE '@[0-9a-f]{40}' || true)"
  if [ -n "${hits}" ]; then
    note "action not pinned by a 40-character SHA: ${hits}"
    return 1
  fi
}

provider_hits() {
  LC_ALL=C grep -aoE "${provider_pattern}" "$1" 2>/dev/null | wc -l | tr -d '[:space:]'
}

scan_paths() {
  scanned=0
  provider_total=0
  proxy_files=0
  unread=0
  list="$(find "$@" -type f 2>/dev/null | LC_ALL=C sort)"
  while IFS= read -r file; do
    [ -n "${file}" ] || continue
    scanned=$((scanned + 1))
    [ -r "${file}" ] || unread=$((unread + 1))
    case "$(basename "${file}")" in
      *"${proxy_name}"*)
        note "packaged file named ${proxy_name}: ${file}"
        proxy_files=$((proxy_files + 1))
        ;;
    esac
    hits="$(provider_hits "${file}")"
    if [ "${hits}" -gt 0 ]; then
      note "${hits} provider endpoint or credential name hits in ${file}:"
      LC_ALL=C grep -aobE "${provider_pattern}" "${file}" | head -20 >&2
      provider_total=$((provider_total + hits))
    fi
  done <<EOF
${list}
EOF
}

help_has_no_agent() {
  node -e '
    let text = ""
    process.stdin.on("data", (chunk) => (text += chunk))
    process.stdin.on("end", () => {
      let parsed
      try {
        parsed = JSON.parse(text)
      } catch {
        process.exit(4)
      }
      const names = Array.isArray(parsed.commands) ? parsed.commands.map((command) => command && command.name) : []
      if (names.length === 0) process.exit(5)
      process.exit(names.includes("agent") ? 1 : 0)
    })
  '
}

pin_workspace_deps() {
  node -e '
    const fs = require("fs")
    const path = require("path")
    const dir = path.resolve(process.argv[1])
    const file = path.join(dir, "package.json")
    const pkg = JSON.parse(fs.readFileSync(file, "utf8"))
    const parent = path.dirname(dir)
    const versions = new Map()
    for (const entry of fs.readdirSync(parent, { withFileTypes: true })) {
      const sibling = path.join(parent, entry.name, "package.json")
      if (!entry.isDirectory() || !fs.existsSync(sibling)) continue
      const meta = JSON.parse(fs.readFileSync(sibling, "utf8"))
      if (typeof meta.name === "string" && typeof meta.version === "string") versions.set(meta.name, meta.version)
    }
    const semver = /^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$/
    const prefixes = { "*": "", "^": "^", "~": "~" }
    const numeric = "(?:0|[1-9][0-9]*)"
    const wild = "(?:[xX*]|" + numeric + ")"
    const full = numeric + "\\." + numeric + "\\." + numeric + "(?:-[0-9A-Za-z.-]+)?(?:\\+[0-9A-Za-z.-]+)?"
    const partial = "(?:" + full + "|" + wild + "(?:\\." + wild + "(?:\\." + wild + ")?)?)"
    const comparator = "(?:<=|>=|<|>|=|\\^|~>?)?" + partial
    const clause = "(?:" + partial + " - " + partial + "|" + comparator + "(?: " + comparator + ")*)"
    const validRange = new RegExp("^" + clause + "(?: \\|\\| " + clause + ")*$")
    let refused = 0
    let pinned = 0
    for (const field of ["dependencies", "optionalDependencies", "peerDependencies", "devDependencies"]) {
      const deps = pkg[field]
      if (deps === null || typeof deps !== "object") continue
      for (const [name, spec] of Object.entries(deps)) {
        if (typeof spec !== "string" || !spec.startsWith("workspace:")) continue
        const range = spec.slice("workspace:".length)
        const version = versions.get(name)
        let concrete = ""
        if (Object.hasOwn(prefixes, range)) {
          if (version !== undefined && semver.test(version)) concrete = prefixes[range] + version
        } else {
          concrete = range
        }
        if (!validRange.test(concrete)) {
          process.stderr.write("cannot pin " + field + "." + name + " " + spec + ": the result is not a semver version or range\n")
          refused++
          continue
        }
        deps[name] = concrete
        pinned++
        process.stderr.write("pinned " + field + "." + name + " " + spec + " -> " + concrete + "\n")
      }
    }
    if (refused > 0) process.exit(1)
    const text = JSON.stringify(pkg, null, 2) + "\n"
    if (text.includes("\"workspace:")) process.exit(1)
    fs.writeFileSync(file, text)
    process.stdout.write(String(pinned) + "\n")
  ' "$1"
}

workspace_specifiers() {
  grep -c '"workspace:' "$1" 2>/dev/null || true
}

packed_file_size() {
  node -e '
    const fs = require("fs")
    let parsed
    try {
      parsed = JSON.parse(fs.readFileSync(process.argv[1], "utf8"))
    } catch {
      process.exit(1)
    }
    const files = Array.isArray(parsed) && parsed.length === 1 && Array.isArray(parsed[0].files) ? parsed[0].files : []
    const hit = files.find((entry) => entry && entry.path === process.argv[2])
    if (hit === undefined || typeof hit.size !== "number") process.exit(1)
    process.stdout.write(String(hit.size) + "\n")
  ' "$1" "$2"
}

check_publish_pins() {
  facts_check pin "$1"
}

step_lines() {
  awk -v step="$2" '
    /^[[:space:]]*$/ { if (found) print; next }
    { match($0, /^ */); ind = RLENGTH }
    found && ind <= base { exit }
    found { print; next }
    { line = $0; sub(/^ */, "", line) }
    line == "- name: " step { found = 1; base = ind; print }
  ' "$1"
}

step_run() {
  step_lines "$1" "$2" | awk '
    /^[[:space:]]*$/ { if (block) print ""; next }
    { match($0, /^ */); ind = RLENGTH; line = substr($0, ind + 1) }
    block && ind <= key { block = 0 }
    block { if (body < 0) body = ind; print substr($0, body + 1); next }
    line ~ /^run:[[:space:]]*[|]/ { block = 1; key = ind; body = -1; next }
    line ~ /^run:[[:space:]]/ { sub(/^run:[[:space:]]*/, "", line); print line }
  '
}

step_has_line() {
  step_lines "$1" "$2" | sed -e 's/^ *//' | grep -qxF -- "$3"
}

step_unconditional() {
  [ -n "$(step_lines "$1" "$2")" ] && ! step_lines "$1" "$2" | grep -qE '^ +(- )?(if|continue-on-error):'
}

step_at() {
  grep -nxE " +- name: $2" "$1" | head -1 | cut -d: -f1
}

binary_ext() {
  case "$1" in *windows*) printf '.exe' ;; esac
}

package_suffix() {
  case "$1" in
    aarch64-apple-darwin) printf 'darwin-arm64' ;;
    x86_64-apple-darwin) printf 'darwin-x64' ;;
    x86_64-unknown-linux-gnu) printf 'linux-x64-gnu' ;;
    aarch64-unknown-linux-gnu) printf 'linux-arm64-gnu' ;;
    x86_64-pc-windows-msvc) printf 'win32-x64' ;;
  esac
}

expand_matrix() {
  sed -e "s/\${{ matrix\.target }}/$1/g" -e "s/\${{ matrix\.ext }}/$2/g"
}

run_step() {
  step_script="$(step_run "$1" "$2" | expand_matrix "$4" "$5")"
  box="$3"
  shift 5
  [ -n "${step_script}" ] || return 1
  (cd "${box}" && env -i PATH="${box}/stubs:/usr/bin:/bin" HOME="${box}" GITHUB_WORKSPACE="${box}" RUNNER_TEMP="${box}" "$@" \
    bash --noprofile --norc -eo pipefail -c "${step_script}") >>"${box}/step.log" 2>&1
}

stub() {
  mkdir -p "$1/stubs"
  printf '#!/bin/sh\n%s\n' "$3" >"$1/stubs/$2"
  chmod +x "$1/stubs/$2"
}

check_stages_both() {
  step_unconditional "$1" 'Stage binaries' || return 1
  guard_box="$(mktemp -d "${scratch}/stage.XXXXXX")"
  for target in ${all_targets}; do
    ext="$(binary_ext "${target}")"
    case_box="${guard_box}/${target}"
    mkdir -p "${case_box}/target/${target}/release"
    for name in ${shipped_binaries}; do
      printf '%s %s\n' "${name}" "${target}" >"${case_box}/target/${target}/release/${name}${ext}"
    done
    run_step "$1" 'Stage binaries' "${case_box}" "${target}" "${ext}" || return 1
    for name in ${shipped_binaries}; do
      cmp -s "${case_box}/target/${target}/release/${name}${ext}" "${case_box}/dist/${name}-${target}${ext}" || return 1
    done
  done
}

check_signs_both() {
  sign_step='Notarize macOS binaries'
  step_has_line "$1" "${sign_step}" "if: runner.os == 'macOS'" || return 1
  guard_box="$(mktemp -d "${scratch}/sign.XXXXXX")"
  for target in aarch64-apple-darwin x86_64-apple-darwin; do
    case_box="${guard_box}/${target}"
    mkdir -p "${case_box}/dist"
    stub "${case_box}" security 'exit 0'
    stub "${case_box}" openssl 'echo password'
    stub "${case_box}" codesign 'printf "%s\n" "$*" >>"$HOME/codesign.log"'
    stub "${case_box}" ditto 'printf "%s\n" "$4" >"$5"'
    stub "${case_box}" xcrun 'cat "$3" >>"$HOME/notarized.log"'
    step_env="$(step_lines "$1" "${sign_step}" | sed -n 's/^ *\([A-Z_][A-Z0-9_]*\): \(dist\/.*\)$/\1=\2/p' | expand_matrix "${target}" '')"
    run_step "$1" "${sign_step}" "${case_box}" "${target}" '' \
      APPLE_CERTIFICATE_P12_BASE64=aGk= APPLE_CERTIFICATE_PASSWORD=p APPLE_SIGNING_IDENTITY=i \
      APPLE_ID=a APPLE_TEAM_ID=t APPLE_APP_PASSWORD=w ${step_env} || return 1
    for name in ${shipped_binaries}; do
      grep -qE -- "--sign .* dist/${name}-${target}\$" "${case_box}/codesign.log" 2>/dev/null || return 1
      grep -qxF "dist/${name}-${target}" "${case_box}/notarized.log" 2>/dev/null || return 1
    done
  done
}

check_uploads_both() {
  for name in ${shipped_binaries}; do
    upload_step="Upload ${name} artifact"
    step_unconditional "$1" "${upload_step}" || return 1
    step_has_line "$1" "${upload_step}" "name: ${name}-\${{ matrix.target }}" || return 1
    step_has_line "$1" "${upload_step}" "path: dist/${name}-\${{ matrix.target }}\${{ matrix.ext }}" || return 1
    step_has_line "$1" "${upload_step}" 'if-no-files-found: error' || return 1
  done
}

check_scans_both() {
  step_unconditional "$1" 'Release content check' || return 1
  [ "$(step_run "$1" 'Release content check')" = 'bash scripts/verify/release-dryrun.sh --scan dist' ] || return 1
  staged_at="$(step_at "$1" 'Stage binaries')"
  scanned_at="$(step_at "$1" 'Release content check')"
  uploaded_at="$(step_at "$1" 'Upload napl artifact')"
  [ -n "${staged_at}" ] && [ -n "${uploaded_at}" ] && [ "${staged_at}" -lt "${scanned_at}" ] && [ "${scanned_at}" -lt "${uploaded_at}" ]
}

check_assets_both() {
  [ "$(grep -cE '^ +pattern: napl-\*$' "$1")" = '3' ] &&
    grep -qE '^ +subject-path: artifacts/napl-\*$' "$1" &&
    grep -qE '^ +run: gh release create "\$\{TAG\}" release-assets/\* ' "$1"
}

check_places_both() {
  place_step='Place binaries into platform packages'
  step_unconditional "$1" "${place_step}" || return 1
  guard_box="$(mktemp -d "${scratch}/place.XXXXXX")"
  mkdir -p "${guard_box}/artifacts"
  for target in ${all_targets}; do
    ext="$(binary_ext "${target}")"
    mkdir -p "${guard_box}/npm/binary-$(package_suffix "${target}")"
    for name in ${shipped_binaries}; do
      printf '%s %s\n' "${name}" "${target}" >"${guard_box}/artifacts/${name}-${target}${ext}"
    done
  done
  run_step "$1" "${place_step}" "${guard_box}" '' '' || return 1
  for target in ${all_targets}; do
    ext="$(binary_ext "${target}")"
    for name in ${shipped_binaries}; do
      placed="${guard_box}/npm/binary-$(package_suffix "${target}")/${name}${ext}"
      cmp -s "${guard_box}/artifacts/${name}-${target}${ext}" "${placed}" || return 1
      [ -n "${ext}" ] || [ -x "${placed}" ] || return 1
    done
  done
}

check_packages_both() {
  guard_box="$(mktemp -d "${scratch}/packages.XXXXXX")"
  node -e '
    const fs = require("fs")
    const path = require("path")
    const { spawnSync } = require("child_process")
    const [npm, box] = process.argv.slice(1)
    const commands = ["napl", "napl-sync"]
    const read = (dir) => JSON.parse(fs.readFileSync(path.join(npm, dir, "package.json"), "utf8"))
    const refuse = (message) => {
      process.stderr.write(message + "\n")
      process.exit(1)
    }
    const suffixes = ["darwin-arm64", "darwin-x64", "linux-arm64-gnu", "linux-x64-gnu", "win32-x64"]
    for (const suffix of suffixes) {
      const files = read("binary-" + suffix).files || []
      const ext = suffix.startsWith("win32") ? ".exe" : ""
      for (const command of commands) {
        if (!files.includes(command + ext)) refuse("binary-" + suffix + " does not ship " + command + ext)
      }
      if (files.some((file) => file.includes("napl-usage-proxy"))) refuse("binary-" + suffix + " ships the proxy")
    }
    const main = read("napl-lang")
    const installed = path.join(box, "node_modules", "napl-lang")
    for (const file of ["package.json", ...main.files]) {
      fs.mkdirSync(path.dirname(path.join(installed, file)), { recursive: true })
      fs.copyFileSync(path.join(npm, "napl-lang", file), path.join(installed, file))
    }
    const host = process.platform + "-" + process.arch + (process.platform === "linux" ? "-gnu" : "")
    const platform = path.join(box, "node_modules", "@napl-lang", "binary-" + host)
    fs.mkdirSync(platform, { recursive: true })
    for (const file of read("binary-" + host).files) {
      if (!commands.includes(file)) continue
      fs.writeFileSync(path.join(platform, file), "#!/bin/sh\necho " + file + " \"$@\"\n", { mode: 0o755 })
    }
    for (const command of commands) {
      const shim = (main.bin || {})[command]
      if (shim === undefined) refuse("napl-lang offers no " + command + " command")
      const run = spawnSync(process.execPath, [path.join(installed, shim), "probe"], { encoding: "utf8" })
      if (run.status !== 0 || run.stdout !== command + " probe\n") refuse(command + " started " + run.stdout + run.stderr)
    }
  ' "$1" "${guard_box}"
}

edit_package() {
  node -e '
    const fs = require("fs")
    const file = process.argv[1]
    const pkg = JSON.parse(fs.readFileSync(file, "utf8"))
    new Function("pkg", process.argv[2])(pkg)
    fs.writeFileSync(file, JSON.stringify(pkg, null, 2) + "\n")
  ' "$1" "$2"
}

version_line_ok() {
  "$1" --version >"$2" 2>"$3"
  version_exit=$?
  [ "${version_exit}" -eq 0 ] || return 1
  [ "$(wc -l <"$2" | tr -d '[:space:]')" = '1' ] || return 1
  grep -qE '^napl [0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.+-]+)?$' "$2"
}

packed_commands() {
  rm -rf "${out}/tarballs" "${out}/npm-prefix"
  mkdir -p "${out}/tarballs" "${out}/npm-prefix"
  for package in napl-lang binary-linux-x64-gnu; do
    (cd "${out}/npm/${package}" && npm_config_cache="${out}/npm-cache" npm pack --pack-destination "${out}/tarballs") \
      >"${out}/logs/npm-tarball-${package}.log" 2>&1
  done
  npm_config_cache="${out}/npm-cache" npm install --prefix "${out}/npm-prefix" --offline --no-audit --no-fund "${out}/tarballs/"*.tgz \
    >"${out}/logs/npm-install.log" 2>&1
  check npm-install-from-tarballs $? "see ${out}/logs/npm-install.log"
  version_line_ok "${out}/npm-prefix/node_modules/.bin/napl" "${out}/logs/npm-napl.out" "${out}/logs/npm-napl.err"
  check npm-napl-command-starts-napl $? "see ${out}/logs/npm-napl.out"
  "${out}/npm-prefix/node_modules/.bin/napl-sync" --help >"${out}/logs/npm-napl-sync.out" 2>"${out}/logs/npm-napl-sync.err"
  verdict=$?
  grep -qF 'napl-sync login' "${out}/logs/npm-napl-sync.out" || verdict=1
  check npm-napl-sync-command-starts-napl-sync "${verdict}" "see ${out}/logs/npm-napl-sync.out"
}

smoke_binary() {
  asset="$1"
  sync_asset="$(dirname "${asset}")/napl-sync-${host_triple}"
  "${asset}" --help >"${out}/logs/help.json" 2>"${out}/logs/help.err"
  help_exit=$?
  help_has_no_agent <"${out}/logs/help.json"
  verdict=$?
  [ "${help_exit}" -eq 0 ] || verdict=6
  check help-has-no-agent "${verdict}" "napl --help exit ${help_exit}, verdict ${verdict} (1 agent listed, 4 not JSON, 5 no commands)"

  rm -rf "${out}/install"
  NAPL_LOCAL_ASSET="${asset}" NAPL_INSTALL="${out}/install/bin" sh "${root}/install.sh" >"${out}/logs/install.log" 2>&1
  install_exit=$?
  installed="${out}/install/bin/napl"
  verdict=1
  if [ "${install_exit}" -eq 0 ] && [ -x "${installed}" ] && cmp -s "${asset}" "${installed}" &&
    [ -x "${installed}-sync" ] && cmp -s "${sync_asset}" "${installed}-sync"; then
    verdict=0
  fi
  check install-from-local-asset "${verdict}" "install.sh exit ${install_exit}, see ${out}/logs/install.log"

  rm -rf "${out}/lone"
  mkdir -p "${out}/lone"
  cp "${asset}" "${out}/lone/napl-${host_triple}"
  printf 'older napl\n' >"${installed}"
  NAPL_LOCAL_ASSET="${out}/lone/napl-${host_triple}" NAPL_INSTALL="${out}/install/bin" sh "${root}/install.sh" >"${out}/logs/install-lone.log" 2>&1
  lone_exit=$?
  verdict=1
  if [ "${lone_exit}" -ne 0 ] && [ "$(cat "${installed}")" = 'older napl' ] && cmp -s "${sync_asset}" "${installed}-sync"; then
    verdict=0
  fi
  check install-without-napl-sync-changes-nothing "${verdict}" "install.sh exit ${lone_exit}, see ${out}/logs/install-lone.log"
  cp "${asset}" "${installed}"
  chmod +x "${installed}"

  "${installed}-sync" --help >"${out}/logs/sync-help.json" 2>"${out}/logs/sync-help.err"
  verdict=$?
  grep -qF 'napl-sync login' "${out}/logs/sync-help.json" || verdict=1
  check napl-sync-help "${verdict}" "see ${out}/logs/sync-help.json"

  version_line_ok "${installed}" "${out}/logs/version.out" "${out}/logs/version.err"
  verdict=$?
  measure version_exit "${version_exit}"
  check napl-version "${verdict}" "napl --version exit ${version_exit}, want one stdout line 'napl <semver>', see ${out}/logs/version.out"

  rm -rf "${out}/fixture"
  mkdir -p "${out}/fixture"
  git -C "${out}/fixture" -c init.defaultBranch=main init -q >"${out}/logs/fixture-git.log" 2>&1
  (cd "${out}/fixture" && "${installed}" init) >"${out}/logs/init.json" 2>"${out}/logs/init.err"
  init_exit=$?
  verdict=1
  if [ "${init_exit}" -eq 0 ] && [ -d "${out}/fixture/.napl/store" ] && grep -q '"outcome":"initialized"' "${out}/logs/init.json"; then
    verdict=0
  fi
  check napl-init-in-fixture "${verdict}" "napl init exit ${init_exit}, see ${out}/logs/init.json"
}

run_self_test() {
  prepare_out self-test
  require_tools awk grep sed find cmp node git
  sut_rev="$(local_rev)"
  sut_bin="${workflow_dir}/release.yml"
  scratch="${out}/scratch"
  rm -rf "${scratch}"
  mkdir -p "${scratch}"

  bash "${root}/scripts/verify/release-version.sh" >&2
  check release-carries-one-version $?
  check_guards "${workflow_dir}/release.yml"
  check publish-steps-guarded $? "see the lines above"
  measure guarded_publishing_steps "${guarded_steps}"
  check_dispatch_default "${workflow_dir}/release.yml"
  check dispatch-default-true $?
  check_structure "${workflow_dir}/release.yml"
  check workflow-structure $? "see the lines above"
  check_build_commands "${workflow_dir}/release.yml"
  check build-default-features $?
  check_legacy "${workflow_dir}"
  check no-legacy-rust-or-napl-cli $?
  check_pins "${workflow_dir}"
  check actions-sha-pinned $?
  check_publish_pins "${workflow_dir}/release.yml"
  check publish-pins-workspace-deps $? "see the line above"
  check_stages_both "${workflow_dir}/release.yml"
  check release-stages-both-binaries $?
  check_signs_both "${workflow_dir}/release.yml"
  check release-signs-both-binaries $?
  check_uploads_both "${workflow_dir}/release.yml"
  check release-uploads-both-binaries $?
  check_scans_both "${workflow_dir}/release.yml"
  check release-scans-both-binaries $?
  check_assets_both "${workflow_dir}/release.yml"
  check release-attests-and-releases-both-binaries $?
  check_places_both "${workflow_dir}/release.yml"
  check release-places-both-binaries-in-packages $?
  check_packages_both "${root}/npm"
  check npm-packages-hold-and-offer-both $?

  mutations=0
  mutate() {
    name="$1"
    expect="$2"
    dir="${scratch}/mutation-${name}"
    mkdir -p "${dir}"
    cp "${workflow_dir}"/*.yml "${dir}/"
    printf '%s\n' "$3" >"${dir}/release.yml"
    if cmp -s "${workflow_dir}/release.yml" "${dir}/release.yml"; then
      record "mutation-${name}" fail "the mutation left release.yml unchanged, so it tests nothing"
      return
    fi
    case "${expect}" in
      guard) check_guards "${dir}/release.yml" 2>/dev/null ;;
      structure) check_structure "${dir}/release.yml" 2>/dev/null ;;
      default) check_dispatch_default "${dir}/release.yml" 2>/dev/null ;;
      build) check_build_commands "${dir}/release.yml" 2>/dev/null ;;
      pins) check_pins "${dir}" 2>/dev/null ;;
      legacy) check_legacy "${dir}" 2>/dev/null ;;
      pin) check_publish_pins "${dir}/release.yml" 2>/dev/null ;;
      stage) check_stages_both "${dir}/release.yml" 2>/dev/null ;;
      sign) check_signs_both "${dir}/release.yml" 2>/dev/null ;;
      upload) check_uploads_both "${dir}/release.yml" 2>/dev/null ;;
      scan) check_scans_both "${dir}/release.yml" 2>/dev/null ;;
      assets) check_assets_both "${dir}/release.yml" 2>/dev/null ;;
      place) check_places_both "${dir}/release.yml" 2>/dev/null ;;
    esac
    caught=$?
    mutations=$((mutations + 1))
    if [ "${caught}" -ne 0 ]; then record "mutation-${name}" pass; else record "mutation-${name}" fail "the ${expect} check accepted a mutated workflow"; fi
  }
  mutate_packages() {
    name="$1"
    dir="${scratch}/mutation-${name}"
    rm -rf "${dir}"
    cp -R "${root}/npm" "${dir}"
    shift
    "$@" "${dir}"
    if diff -r -q "${root}/npm" "${dir}" >/dev/null 2>&1; then
      record "mutation-${name}" fail "the mutation left npm/ unchanged, so it tests nothing"
      return
    fi
    mutations=$((mutations + 1))
    if check_packages_both "${dir}" 2>/dev/null; then
      record "mutation-${name}" fail "the packages check accepted mutated packages"
    else
      record "mutation-${name}" pass
    fi
  }
  in_package() {
    edit_package "$3/$1/package.json" "$2"
  }
  wrong_launcher() {
    sed -e "s/launch('napl-sync')/launch('napl')/" "${root}/npm/napl-lang/bin/napl-sync.js" >"$1/napl-lang/bin/napl-sync.js"
  }
  drop_line() {
    grep -vF -- "$1" "$2"
  }
  drop_if_after_step() {
    awk -v step="$1" '
      index($0, "- name: " step) { armed = 1; print; next }
      armed && $0 ~ /^[[:space:]]+if:/ { armed = 0; next }
      { print }
    ' "$2"
  }
  weaken_if_after_step() {
    awk -v step="$1" '
      index($0, "- name: " step) { armed = 1; print; next }
      armed && $0 ~ /^[[:space:]]+if:/ { armed = 0; sub(/if:.*/, "if: always()"); print; next }
      { print }
    ' "$2"
  }
  drop_job_if() {
    awk -v job="$1" '
      $0 == "  " job ":" { armed = 1; print; next }
      armed && $0 ~ /^    if:/ { armed = 0; next }
      { print }
    ' "$2"
  }
  insert_after() {
    ANCHOR="$1" TEXT="$2" awk '{ print } index($0, ENVIRON["ANCHOR"]) && !done { print ENVIRON["TEXT"]; done = 1 }' "$3"
  }
  replace_first() {
    FROM="$1" TO="$2" awk '!done && (i = index($0, ENVIRON["FROM"])) { $0 = substr($0, 1, i - 1) ENVIRON["TO"] substr($0, i + length(ENVIRON["FROM"])); done = 1 } { print }' "$3"
  }
  append_lines() {
    cat "$2"
    printf '%s\n' "$1"
  }
  insert_before() {
    ANCHOR="$1" TEXT="$2" awk 'index($0, ENVIRON["ANCHOR"]) && !done { print ENVIRON["TEXT"]; done = 1 } { print }' "$3"
  }
  pin_anchor='- name: Pin workspace dependencies of the main package'
  pin_step_name="      ${pin_anchor}"
  pin_step_run="        run: ${pin_command}"
  move_pin_before() {
    grep -vxF -e "${pin_step_name}" -e "${pin_step_run}" "$2" >"${scratch}/without-pin.yml"
    insert_before "$1" "${pin_step_name}"$'\n'"${pin_step_run}" "${scratch}/without-pin.yml"
  }
  sha_literal='0123456789abcdef0123456789abcdef01234567'
  workflow="${workflow_dir}/release.yml"
  mutate step-guard-removed guard "$(drop_if_after_step 'Publish main package' "${workflow}")"
  mutate step-guard-weakened guard "$(weaken_if_after_step 'Create GitHub release' "${workflow}")"
  mutate job-guard-removed guard "$(drop_job_if 'github-release' "${workflow}")"
  mutate unguarded-publish-step guard "$(insert_after 'subject-path: artifacts/napl-*' '      - run: npm publish --access public' "${workflow}")"
  mutate publish-outside-steps guard "$(insert_after 'NPM_CONFIG_PROVENANCE' '      PUBLISH_COMMAND: gh release create v0' "${workflow}")"
  mutate token-in-unguarded-step guard "$(insert_after 'merge-multiple: true' "        env: {NODE_AUTH_TOKEN: \"\${{ secrets.NPM_TOKEN }}\"}" "${workflow}")"
  mutate dispatch-default-false default "$(replace_first 'default: true' 'default: false' "${workflow}")"
  mutate dispatch-type-string default "$(replace_first 'type: boolean' 'type: string' "${workflow}")"
  mutate build-workspace build "$(replace_first '-p napl -p napl-sync --target' '--workspace --target' "${workflow}")"
  mutate build-agent-feature build "$(replace_first '-p napl -p napl-sync --target' '-p napl -p napl-sync --features agent --target' "${workflow}")"
  mutate build-drops-napl-sync build "$(replace_first 'cargo build --release --locked -p napl -p napl-sync' 'cargo build --release --locked -p napl' "${workflow}")"
  mutate cross-build-drops-napl-sync build "$(replace_first 'cross build --release --locked -p napl -p napl-sync' 'cross build --release --locked -p napl' "${workflow}")"
  mutate stage-drops-napl-sync stage "$(replace_first 'for name in napl napl-sync; do' 'for name in napl; do' "${workflow}")"
  mutate sign-drops-napl-sync sign "$(replace_first 'for binary in "${BINARY}" "${SYNC_BINARY}"; do' 'for binary in "${BINARY}"; do' "${workflow}")"
  mutate sign-points-twice-at-napl sign "$(replace_first 'SYNC_BINARY: dist/napl-sync-' 'SYNC_BINARY: dist/napl-' "${workflow}")"
  mutate upload-drops-napl-sync upload "$(drop_line 'path: dist/napl-sync-' "${workflow}")"
  mutate scan-narrowed-to-napl scan "$(replace_first '--scan dist' '--scan "dist/napl-${{ matrix.target }}${{ matrix.ext }}"' "${workflow}")"
  mutate scan-conditional scan "$(insert_after '- name: Release content check' '        if: false' "${workflow}")"
  mutate attest-narrowed-to-napl assets "$(replace_first 'subject-path: artifacts/napl-*' 'subject-path: artifacts/napl-[!s]*' "${workflow}")"
  mutate release-narrowed-to-napl assets "$(replace_first 'release-assets/* ' 'release-assets/napl-[!s]* ' "${workflow}")"
  mutate place-drops-napl-sync place "$(replace_first 'cp "artifacts/${name}-${triple}" "npm/binary-${suffix}/${name}"' 'cp "artifacts/napl-${triple}" "npm/binary-${suffix}/napl"' "${workflow}")"
  mutate place-drops-windows-napl-sync place "$(replace_first 'cp "artifacts/${name}-x86_64-pc-windows-msvc.exe" "npm/binary-win32-x64/${name}.exe"' 'cp "artifacts/napl-x86_64-pc-windows-msvc.exe" "npm/binary-win32-x64/napl.exe"' "${workflow}")"
  mutate unpinned-action pins "$(replace_first 'actions/checkout@9c091bb21b7c1c1d1991bb908d89e4e9dddfe3e0' 'actions/checkout@v4' "${workflow}")"
  mutate legacy-crate legacy "$(replace_first '-p napl -p napl-sync --target' '-p napl-cli --target' "${workflow}")"
  mutate job-without-guard guard "$(append_lines $'\n  extra:\n    needs: build\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo hello' "${workflow}")"
  mutate reusable-workflow-secrets-inherit guard "$(append_lines $'\n  extra:\n    needs: build\n    uses: some-org/release-workflows/.github/workflows/npm.yml@'"${sha_literal}"$'\n    secrets: inherit' "${workflow}")"
  mutate yaml-anchor guard "$(replace_first 'NPM_CONFIG_PROVENANCE: "true"' 'NPM_CONFIG_PROVENANCE: &provenance "true"' "${workflow}")"
  mutate yaml-alias guard "$(replace_first 'NPM_CONFIG_PROVENANCE: "true"' 'NPM_CONFIG_PROVENANCE: *provenance' "${workflow}")"
  mutate attest-run-step guard "$(insert_after 'subject-path: artifacts/napl-*' '      - run: echo hello' "${workflow}")"
  mutate attest-unlisted-action guard "$(insert_after 'subject-path: artifacts/napl-*' '      - uses: some-org/ship-it@'"${sha_literal}" "${workflow}")"
  mutate publish-release-api-script guard "$(insert_after 'run: bash scripts/verify/release-dryrun.sh --scan dist' $'      - uses: actions/github-script@'"${sha_literal}"$'\n        with:\n          script: github.rest.repos.createRelease({})' "${workflow}")"
  mutate guard-open-on-null guard "$(replace_first "'workflow_dispatch' && format('{0}', inputs.dry_run) == 'false'" "'workflow_dispatch' && inputs.dry_run == false" "${workflow}")"
  mutate publish-flag-before-verb guard "$(insert_after 'run: bash scripts/verify/release-dryrun.sh --scan dist' '      - run: npm -w napl-lang publish --access public' "${workflow}")"
  mutate publish-pnpm-recursive guard "$(insert_after 'run: bash scripts/verify/release-dryrun.sh --scan dist' '      - run: pnpm -r publish --access public --no-git-checks' "${workflow}")"
  mutate publish-changeset guard "$(insert_after 'run: bash scripts/verify/release-dryrun.sh --scan dist' '      - run: pnpm changeset publish' "${workflow}")"
  mutate publish-line-continuation guard "$(insert_after 'run: bash scripts/verify/release-dryrun.sh --scan dist' $'      - run: |\n          npm \\\n            publish --access public' "${workflow}")"
  mutate publish-quoted-tool guard "$(insert_after 'run: bash scripts/verify/release-dryrun.sh --scan dist' $'      - run: \'"npm" publish --access public\'' "${workflow}")"
  mutate publish-pin-dropped pin "$(replace_first 'run: bash scripts/verify/release-dryrun.sh --pin-workspace-deps npm/napl-lang' 'run: "true"' "${workflow}")"
  mutate publish-pin-conditional pin "$(insert_after '- name: Pin workspace dependencies of the main package' '        if: false' "${workflow}")"
  mutate publish-pin-continue-on-error pin "$(insert_after "${pin_anchor}" '        continue-on-error: true' "${workflow}")"
  mutate publish-pin-continue-on-error-guard guard "$(insert_after "${pin_anchor}" '        continue-on-error: true' "${workflow}")"
  mutate publish-pin-continue-on-error-quoted pin "$(insert_after "${pin_anchor}" '        continue-on-error: "true"' "${workflow}")"
  mutate publish-pin-continue-on-error-expression pin "$(insert_after "${pin_anchor}" $'        continue-on-error: ${{ true }}' "${workflow}")"
  mutate publish-runs-after-failed-pin pin "$(weaken_if_after_step 'Publish main package' "${workflow}")"
  mutate publish-command-before-pin-other-name pin "$(insert_before "${pin_anchor}" $'      - name: Ship main package\n        if: '"${publish_guard}"$'\n        env:\n          NODE_AUTH_TOKEN: ${{ secrets.NPM_TOKEN }}\n        run: cd npm/napl-lang && npm pkg delete private && npm publish --provenance --access public' "${workflow}")"
  mutate publish-action-before-pin pin "$(insert_before "${pin_anchor}" $'      - uses: JS-DevTools/npm-publish@'"${sha_literal}"$'\n        if: '"${publish_guard}" "${workflow}")"
  mutate pin-after-platform-publish pin "$(move_pin_before '- name: Publish main package' "${workflow}")"
  mutate pin-after-main-publish pin "$(move_pin_before '  github-release:' "${workflow}")"
  mutate publish-gh-api-post guard "$(insert_after 'run: bash scripts/verify/release-dryrun.sh --scan dist' "      - run: gh api -X POST repos/\${{ github.repository }}/releases -f tag_name=v0" "${workflow}")"
  mutate publish-action-npm guard "$(insert_after 'run: bash scripts/verify/release-dryrun.sh --scan dist' '      - uses: JS-DevTools/npm-publish@'"${sha_literal}" "${workflow}")"
  mutate publish-action-release guard "$(insert_after 'run: bash scripts/verify/release-dryrun.sh --scan dist' '      - uses: ncipollo/release-action@'"${sha_literal}" "${workflow}")"
  mutate secret-lowercase-name guard "$(insert_after 'merge-multiple: true' "        env: {NODE_AUTH_TOKEN: \"\${{ secrets.npm_token }}\"}" "${workflow}")"
  mutate secret-to-json guard "$(insert_after 'merge-multiple: true' "        env: {ALL: \"\${{ toJSON(secrets) }}\"}" "${workflow}")"
  mutate secret-off-allowlist guard "$(insert_after 'merge-multiple: true' "        env: {OTHER: \"\${{ secrets.OTHER_TOKEN }}\"}" "${workflow}")"
  mutate secret-job-env guard "$(insert_after 'NPM_CONFIG_PROVENANCE' "      NODE_AUTH_TOKEN: \${{ secrets.NPM_TOKEN }}" "${workflow}")"
  mutate secret-workflow-env guard "$(insert_after 'permissions: {}' $'env:\n  NODE_AUTH_TOKEN: ${{ secrets.NPM_TOKEN }}' "${workflow}")"
  mutate build-contents-write guard "$(replace_first 'contents: read' 'contents: write' "${workflow}")"
  mutate build-id-token-write guard "$(insert_after 'contents: read' '      id-token: write' "${workflow}")"
  mutate permissions-write-all guard "$(replace_first 'permissions: {}' 'permissions: write-all' "${workflow}")"
  mutate permissions-removed guard "$(replace_first 'permissions: {}' '' "${workflow}")"
  mutate trigger-workflow-call structure "$(replace_first '  workflow_dispatch:' $'  workflow_call:\n  workflow_dispatch:' "${workflow}")"
  mutate trigger-tag-glob-widened structure "$(replace_first '- "v*"' '- "*"' "${workflow}")"
  mutate concurrency-cancel-in-progress structure "$(replace_first 'cancel-in-progress: false' 'cancel-in-progress: true' "${workflow}")"
  mutate concurrency-group-unkeyed structure "$(replace_first "-\${{ (github.event_name == 'push' || format('{0}', inputs.dry_run) == 'false') && 'release' || 'dry-run' }}" '' "${workflow}")"
  mutate gh-repo-env-dropped structure "$(replace_first 'GH_REPO:' 'GITHUB_REPOSITORY:' "${workflow}")"
  mutate_packages platform-package-drops-napl-sync in_package binary-linux-arm64-gnu 'pkg.files = pkg.files.filter((file) => file !== "napl-sync")'
  mutate_packages windows-package-drops-napl-sync in_package binary-win32-x64 'pkg.files = pkg.files.filter((file) => file !== "napl-sync.exe")'
  mutate_packages main-package-drops-napl-sync-command in_package napl-lang 'delete pkg.bin["napl-sync"]'
  mutate_packages main-package-drops-the-launcher in_package napl-lang 'pkg.files = pkg.files.filter((file) => file !== "bin/launch.js")'
  mutate_packages napl-sync-command-starts-napl wrong_launcher
  measure mutations "${mutations}"

  plant() {
    printf '\177ELF\002\001\001\000\000\000%s%s\000\000\377\376' "$1" "$2" >"${scratch}/$3"
  }
  planted=0
  for literal in 'api.anthropic|.com' 'api.openai|.com' 'ANTHROPIC|_API_KEY' 'OPENAI|_API_KEY' 'GEMINI|_API_KEY'; do
    planted=$((planted + 1))
    plant "${literal%%|*}" "${literal#*|}" "planted-${planted}.bin"
    hits="$(provider_hits "${scratch}/planted-${planted}.bin")"
    if [ "${hits}" -ge 1 ]; then record "scan-finds-planted-${planted}" pass; else record "scan-finds-planted-${planted}" fail "the byte scan missed a planted literal"; fi
  done
  plant 'application/vnd.claude-cli+json CLAUDE.md anthropic openai gemini api.anthropic.co ' 'anthropic_key GEMINI' 'control.bin'
  hits="$(provider_hits "${scratch}/control.bin")"
  check scan-control-clean "${hits}" "the byte scan flagged ${hits} names that are not endpoints or credentials"

  mkdir -p "${scratch}/staged-with-proxy"
  plant 'napl' '' "staged-with-proxy/napl-x86_64-unknown-linux-gnu"
  plant 'proxy' '' "staged-with-proxy/${proxy_name}"
  scan_paths "${scratch}/staged-with-proxy"
  if [ "${proxy_files}" -eq 1 ]; then record proxy-name-planted-found pass; else record proxy-name-planted-found fail "found ${proxy_files}"; fi

  printf '{"commands":[{"name":"add"},{"name":"agent"}]}' | help_has_no_agent
  if [ $? -eq 1 ]; then record help-check-finds-planted-agent pass; else record help-check-finds-planted-agent fail; fi
  printf '{"commands":[{"name":"add"},{"name":"init"}]}' | help_has_no_agent
  check help-check-control-clean $?
  printf '{"commands":[]}' | help_has_no_agent
  if [ $? -eq 5 ]; then record help-check-rejects-empty pass; else record help-check-rejects-empty fail; fi

  fake_version() {
    printf '#!/bin/sh\nprintf %s\nexit %s\n' "'$2'" "$3" >"${scratch}/version-$1"
    chmod +x "${scratch}/version-$1"
    version_line_ok "${scratch}/version-$1" "${scratch}/version-$1.out" "${scratch}/version-$1.err"
  }
  fake_version good 'napl 0.1.0\n' 0
  check version-check-accepts-one-line $?
  for planted in 'two-lines|napl 0.1.0\nnapl 0.1.0\n|0' 'exit-nonzero|napl 0.1.0\n|3' 'other-name|napl-cli 0.1.0\n|0' 'no-newline|napl 0.1.0|0' 'empty||0'; do
    name="${planted%%|*}"
    rest="${planted#*|}"
    if ! fake_version "${name}" "${rest%|*}" "${rest##*|}"; then
      record "version-check-rejects-${name}" pass
    else
      record "version-check-rejects-${name}" fail
    fi
  done

  pin_root="${scratch}/pin"
  mkdir -p "${pin_root}/main" "${pin_root}/dep-a" "${pin_root}/dep-b" "${pin_root}/stray"
  printf '{"name":"@x/dep-a","version":"1.2.3"}\n' >"${pin_root}/dep-a/package.json"
  printf '{"name":"@x/dep-b","version":"4.5.6-rc.1"}\n' >"${pin_root}/dep-b/package.json"
  printf '{"name":"main","version":"1.2.3","dependencies":{"@x/dep-a":"workspace:~"},"optionalDependencies":{"@x/dep-a":"workspace:*","@x/dep-b":"workspace:^"},"devDependencies":{"@x/dep-b":"workspace:>=4.0.0"}}\n' \
    >"${pin_root}/main/package.json"
  pinned="$(pin_workspace_deps "${pin_root}/main" 2>/dev/null)"
  pin_exit=$?
  verdict=1
  if [ "${pin_exit}" -eq 0 ] && [ "${pinned}" = '4' ] && [ "$(workspace_specifiers "${pin_root}/main/package.json")" = '0' ] &&
    grep -qF '"@x/dep-a": "~1.2.3"' "${pin_root}/main/package.json" &&
    grep -qF '"@x/dep-a": "1.2.3"' "${pin_root}/main/package.json" &&
    grep -qF '"@x/dep-b": "^4.5.6-rc.1"' "${pin_root}/main/package.json" &&
    grep -qF '"@x/dep-b": ">=4.0.0"' "${pin_root}/main/package.json"; then
    verdict=0
  fi
  check pin-rewrites-planted-workspace-specifiers "${verdict}" "pin exit ${pin_exit}, pinned ${pinned:-none}, see ${pin_root}/main/package.json"
  printf '{"name":"stray","version":"1.0.0","optionalDependencies":{"@x/dep-a":"workspace:*","@x/absent":"workspace:*"}}\n' \
    >"${pin_root}/stray/package.json"
  cp "${pin_root}/stray/package.json" "${pin_root}/stray.before.json"
  pin_workspace_deps "${pin_root}/stray" >/dev/null 2>&1
  pin_exit=$?
  verdict=1
  if [ "${pin_exit}" -ne 0 ] && cmp -s "${pin_root}/stray/package.json" "${pin_root}/stray.before.json"; then verdict=0; fi
  check pin-refuses-unknown-package "${verdict}" "pin exit ${pin_exit} on a specifier naming no sibling package"
  pin_refuses() {
    mkdir -p "${pin_root}/refuse-$1"
    printf '%s\n' "$2" >"${pin_root}/refuse-$1/package.json"
    cp "${pin_root}/refuse-$1/package.json" "${pin_root}/refuse-$1.before.json"
    pin_workspace_deps "${pin_root}/refuse-$1" >/dev/null 2>&1
    pin_exit=$?
    verdict=1
    if [ "${pin_exit}" -ne 0 ] && cmp -s "${pin_root}/refuse-$1/package.json" "${pin_root}/refuse-$1.before.json"; then verdict=0; fi
    check "pin-refuses-$1" "${verdict}" "pin exit ${pin_exit}, want non-zero and the file unchanged"
  }
  mkdir -p "${pin_root}/dep-c"
  printf '{"name":"@x/dep-c","version":"latest"}\n' >"${pin_root}/dep-c/package.json"
  pin_head='"name":"refused","version":"1.2.3"'
  pin_refuses overrides-field "{${pin_head},\"optionalDependencies\":{\"@x/dep-a\":\"workspace:*\"},\"overrides\":{\"left-pad\":\"workspace:*\"}}"
  pin_refuses scripts-field "{${pin_head},\"optionalDependencies\":{\"@x/dep-a\":\"workspace:*\"},\"scripts\":{\"x\":\"echo \\\"workspace:*\\\"\"}}"
  pin_refuses path-specifier "{${pin_head},\"optionalDependencies\":{\"@x/dep-a\":\"workspace:../dep-a\"}}"
  pin_refuses space-in-range "{${pin_head},\"optionalDependencies\":{\"@x/dep-a\":\"workspace: *\"}}"
  pin_refuses dist-tag "{${pin_head},\"optionalDependencies\":{\"@x/dep-a\":\"workspace:latest\"}}"
  pin_refuses empty-range "{${pin_head},\"optionalDependencies\":{\"@x/dep-a\":\"workspace:\"}}"
  pin_refuses sibling-version-not-semver "{${pin_head},\"optionalDependencies\":{\"@x/dep-c\":\"workspace:*\"}}"
  mkdir -p "${pin_root}/accept"
  printf '{"name":"accepted","version":"1.2.3","optionalDependencies":{"@x/dep-a":"workspace:>=1.0.0 <2.0.0 || ^3.0.0"}}\n' >"${pin_root}/accept/package.json"
  pin_workspace_deps "${pin_root}/accept" >/dev/null 2>&1
  pin_exit=$?
  verdict=1
  if [ "${pin_exit}" -eq 0 ] && grep -qF '"@x/dep-a": ">=1.0.0 <2.0.0 || ^3.0.0"' "${pin_root}/accept/package.json"; then verdict=0; fi
  check pin-accepts-compound-range "${verdict}" "pin exit ${pin_exit}, see ${pin_root}/accept/package.json"

  rm -rf "${scratch}/npm"
  for package in ${npm_packages}; do
    mkdir -p "${scratch}/npm/${package}"
    cp "${root}/npm/${package}/package.json" "${scratch}/npm/${package}/package.json"
  done
  before="$(workspace_specifiers "${scratch}/npm/napl-lang/package.json")"
  pinned="$(pin_workspace_deps "${scratch}/npm/napl-lang" 2>/dev/null)"
  pin_exit=$?
  after="$(workspace_specifiers "${scratch}/npm/napl-lang/package.json")"
  measure napl_lang_workspace_specifiers_committed "${before:-null}"
  measure napl_lang_workspace_specifiers_pinned_copy "${after:-null}"
  verdict=1
  if [ "${pin_exit}" -eq 0 ] && [ "${after}" = '0' ] && [ "${pinned}" = "${before}" ]; then verdict=0; fi
  check pin-napl-lang-staging-copy "${verdict}" "pin exit ${pin_exit}, ${before:-?} specifiers before, ${after:-?} after, ${pinned:-?} pinned"

  fake_sha='1111111111111111111111111111111111111111'
  fake_other='2222222222222222222222222222222222222222'
  fake_repo='fake-owner/fake-repo'
  fake_root="${scratch}/dispatch"
  rm -rf "${fake_root}"
  mkdir -p "${fake_root}"
  dispatch_case() {
    case_dir="${fake_root}/$1"
    mkdir -p "${case_dir}"
    : >"${case_dir}/gh.log"
    (
      out="${case_dir}/out"
      metrics=''
      failures=''
      fake_resolves="$2"
      fake_head="$3"
      fake_workflow="$4"
      gh() {
        printf 'gh' >>"${case_dir}/gh.log"
        for fake_arg in "$@"; do printf ' [%s]' "${fake_arg}" >>"${case_dir}/gh.log"; done
        printf '\n' >>"${case_dir}/gh.log"
        case "$1 ${2:-}" in
          'auth status') return 0 ;;
          'workflow run')
            fake_ref=''
            fake_prev=''
            for fake_arg in "$@"; do
              if [ "${fake_prev}" = '--ref' ]; then fake_ref="${fake_arg}"; fi
              fake_prev="${fake_arg}"
            done
            if is_sha "${fake_ref}"; then
              printf 'could not create workflow dispatch event: HTTP 422: No ref found for: %s\n' "${fake_ref}" >&2
              return 1
            fi
            touch "${case_dir}/dispatched"
            return 0
            ;;
          'run list')
            printf '4100\n'
            if [ -f "${case_dir}/dispatched" ]; then printf '4242\n'; fi
            return 0
            ;;
          'run view')
            case "$*" in
              *'--json headSha --jq'*) printf '%s\n' "${fake_head}" ;;
              *) printf '{}\n' ;;
            esac
            return 0
            ;;
          'run watch') return 0 ;;
          'api --method')
            case "$*" in
              *'/commits'*) printf '%s\n' "${fake_resolves}" ;;
              *'/contents/.github/workflows/release.yml'*) cat "${fake_workflow}" ;;
              *) return 1 ;;
            esac
            return 0
            ;;
        esac
        return 1
      }
      origin_repo() { printf '%s\n' "${fake_repo}"; }
      sleep() { :; }
      run_dispatch "$5" "$6" "$7"
    ) >"${case_dir}/stdout" 2>"${case_dir}/stderr"
    dispatch_exit=$?
  }
  gh_calls() {
    grep -c "^gh \[$2\] \[$3\]" "${fake_root}/$1/gh.log" || true
  }
  gh_dispatch_exact() {
    grep -cxF "gh [workflow] [run] [release.yml] [--repo] [${fake_repo}] [--ref] [$2] [-f] [dry_run=true]" "${fake_root}/$1/gh.log" || true
  }
  dispatch_reason() {
    grep -qF "\"reason\":\"failed:$2" "${fake_root}/$1/stdout"
  }
  dispatch_case plan "${fake_sha}" "${fake_sha}" "${workflow}" main "${fake_repo}" ''
  verdict=1
  if [ "${dispatch_exit}" -eq 0 ] && [ "$(gh_calls plan workflow run)" = '0' ] &&
    grep -qxF "resolved-sha ${fake_sha}" "${fake_root}/plan/stdout" &&
    grep -qxF "dispatches: gh workflow run release.yml --repo ${fake_repo} --ref main -f dry_run=true" "${fake_root}/plan/stdout"; then
    verdict=0
  fi
  check dispatch-plan-dispatches-nothing-and-names-the-ref "${verdict}" "exit ${dispatch_exit}, see ${fake_root}/plan"
  dispatch_case approved "${fake_sha}" "${fake_sha}" "${workflow}" main "${fake_repo}" "${fake_sha}"
  verdict=1
  if [ "$(gh_calls approved workflow run)" = '1' ] && [ "$(gh_dispatch_exact approved main)" = '1' ] &&
    grep -qF '"ref-at-approved-sha":"pass"' "${fake_root}/approved/stdout" &&
    grep -qF '"dispatch-accepted":"pass"' "${fake_root}/approved/stdout" &&
    grep -qF '"run-head-is-approved-sha":"pass"' "${fake_root}/approved/stdout"; then
    verdict=0
  fi
  check dispatch-approved-sends-ref-name-with-dry-run-true "${verdict}" "see ${fake_root}/approved/gh.log"
  dispatch_case tag-approved "${fake_sha}" "${fake_sha}" "${workflow}" v0.1.0 "${fake_repo}" "${fake_sha}"
  verdict=1
  if [ "$(gh_calls tag-approved workflow run)" = '1' ] && [ "$(gh_dispatch_exact tag-approved v0.1.0)" = '1' ] &&
    grep -qF '"run-head-is-approved-sha":"pass"' "${fake_root}/tag-approved/stdout"; then
    verdict=0
  fi
  check dispatch-approved-sends-tag-name "${verdict}" "see ${fake_root}/tag-approved/gh.log"
  dispatch_case ref-moved "${fake_other}" "${fake_sha}" "${workflow}" main "${fake_repo}" "${fake_sha}"
  verdict=1
  if [ "${dispatch_exit}" -ne 0 ] && [ "$(gh_calls ref-moved workflow run)" = '0' ] && dispatch_reason ref-moved ref-at-approved-sha; then verdict=0; fi
  check dispatch-refuses-when-ref-moved "${verdict}" "exit ${dispatch_exit}, see ${fake_root}/ref-moved"
  dispatch_case other-head "${fake_sha}" "${fake_other}" "${workflow}" main "${fake_repo}" "${fake_sha}"
  verdict=1
  if [ "${dispatch_exit}" -ne 0 ] && [ "$(gh_calls other-head workflow run)" = '1' ] && dispatch_reason other-head run-head-is-approved-sha &&
    [ "$(gh_calls other-head run watch)" = '0' ] && [ "$(gh_calls other-head run download)" = '0' ]; then
    verdict=0
  fi
  check dispatch-fails-closed-when-run-head-differs "${verdict}" "exit ${dispatch_exit}, see ${fake_root}/other-head"
  dispatch_case other-repo "${fake_sha}" "${fake_sha}" "${workflow}" main other-owner/other-repo "${fake_sha}"
  verdict=1
  if [ "${dispatch_exit}" -ne 0 ] && [ "$(gh_calls other-repo workflow run)" = '0' ] && dispatch_reason other-repo repo-is-origin; then verdict=0; fi
  check dispatch-refuses-repo-that-is-not-origin "${verdict}" "exit ${dispatch_exit}, see ${fake_root}/other-repo"
  printf '%s\n' "$(drop_if_after_step 'Publish main package' "${workflow}")" >"${fake_root}/unguarded.yml"
  dispatch_case unguarded "${fake_sha}" "${fake_sha}" "${fake_root}/unguarded.yml" main "${fake_repo}" "${fake_sha}"
  verdict=1
  if [ "${dispatch_exit}" -ne 0 ] && [ "$(gh_calls unguarded workflow run)" = '0' ] && dispatch_reason unguarded sha-publish-steps-guarded; then verdict=0; fi
  check dispatch-refuses-unguarded-workflow-at-sha "${verdict}" "exit ${dispatch_exit}, see ${fake_root}/unguarded"
  printf '%s\n' "$(replace_first "run: ${pin_command}" 'run: "true"' "${workflow}")" >"${fake_root}/unpinned.yml"
  dispatch_case unpinned "${fake_sha}" "${fake_sha}" "${fake_root}/unpinned.yml" main "${fake_repo}" "${fake_sha}"
  verdict=1
  if [ "${dispatch_exit}" -ne 0 ] && [ "$(gh_calls unpinned workflow run)" = '0' ] && dispatch_reason unpinned sha-publish-pins-workspace-deps; then verdict=0; fi
  check dispatch-refuses-unpinned-workflow-at-sha "${verdict}" "exit ${dispatch_exit}, see ${fake_root}/unpinned"

  finish '"publish-steps-guarded":"every step and job that publishes carries the exact dry_run guard","dispatch-default":"true","mutations-caught":"all","binaries-shipped":"napl napl-sync","planted-literals-found":5,"control-hits":0,"version-line":"napl <semver>","napl_lang_workspace_specifiers_pinned_copy":0,"dispatch-path":"driven against a fake gh"'
}

run_local() {
  prepare_out local
  require_tools cargo npm node git sh cmp awk find
  if [ "$(uname -s)" != 'Linux' ] || [ "$(uname -m)" != 'x86_64' ]; then
    cannot_decide "host:$(uname -s)-$(uname -m)" ''
  fi
  sut_rev="$(local_rev)"
  target_dir="${CARGO_TARGET_DIR:-${root}/target}"

  bash "${root}/scripts/verify/release-version.sh" >&2
  check release-carries-one-version $?

  check_build_commands "${workflow_dir}/release.yml"
  check workflow-build-default-features $?

  note "building: ${local_build_command}"
  (cd "${root}" && ${local_build_command}) >"${out}/logs/build.log" 2>&1
  build_exit=$?
  check release-build "${build_exit}" "see ${out}/logs/build.log"
  built_dir="${target_dir}/${host_triple}/release"
  if [ "${build_exit}" -ne 0 ] || [ ! -f "${built_dir}/napl" ] || [ ! -f "${built_dir}/napl-sync" ]; then
    finish ''
  fi

  (cd "${root}" && cargo tree --locked -p napl -p napl-sync -e features -i napl --target "${host_triple}") >"${out}/logs/features-default.txt" 2>&1
  (cd "${root}" && cargo tree --locked -p napl -p napl-sync -e features -i napl --target "${host_triple}" --features napl/agent) >"${out}/logs/features-control.txt" 2>&1
  verdict=1
  if grep -q 'napl feature "default"' "${out}/logs/features-default.txt" &&
    ! grep -q 'feature "agent"' "${out}/logs/features-default.txt" &&
    grep -q 'napl feature "agent"' "${out}/logs/features-control.txt"; then
    verdict=0
  fi
  check build-omits-agent-feature "${verdict}" "see ${out}/logs/features-default.txt and features-control.txt"

  rm -rf "${out}/dist"
  mkdir -p "${out}/dist"
  for name in ${shipped_binaries}; do
    cp "${built_dir}/${name}" "${out}/dist/${name}-${host_triple}"
    chmod +x "${out}/dist/${name}-${host_triple}"
  done
  staged="${out}/dist/napl-${host_triple}"
  sut_bin="${staged}"

  scan_paths "${out}/dist"
  measure staged_files "${scanned}"
  measure provider_hits "${provider_total}"
  check staged-has-no-usage-proxy "${proxy_files}"
  check staged-binary-names-no-provider "${provider_total}"

  rm -rf "${out}/npm"
  mkdir -p "${out}/npm"
  packed=0
  pack_bad=0
  for package in ${npm_packages}; do
    mkdir -p "${out}/npm/${package}"
    (cd "${root}/npm/${package}" && find . -path ./node_modules -prune -o -type f -print) | while IFS= read -r file; do
      mkdir -p "$(dirname "${out}/npm/${package}/${file}")"
      cp -p "${root}/npm/${package}/${file}" "${out}/npm/${package}/${file}"
    done
  done
  for name in ${shipped_binaries}; do
    cp "${out}/dist/${name}-${host_triple}" "${out}/npm/binary-linux-x64-gnu/${name}"
    chmod +x "${out}/npm/binary-linux-x64-gnu/${name}"
  done
  manifest="${out}/npm/napl-lang/package.json"
  pinned="$(pin_workspace_deps "${out}/npm/napl-lang" 2>"${out}/logs/pin-workspace-deps.err")"
  pin_exit=$?
  cp "${manifest}" "${out}/logs/napl-lang-packed-package.json"
  remaining="$(workspace_specifiers "${manifest}")"
  measure workspace_specifiers_pinned "${pinned:-0}"
  measure workspace_specifiers_packed "${remaining:-null}"
  verdict=1
  if [ "${pin_exit}" -eq 0 ] && [ "${remaining}" = '0' ]; then verdict=0; fi
  check napl-lang-manifest-pinned "${verdict}" "pin exit ${pin_exit}, ${remaining:-unreadable} workspace: specifiers left, see ${out}/logs/pin-workspace-deps.err"
  for package in ${npm_packages}; do
    (cd "${out}/npm/${package}" && npm_config_cache="${out}/npm-cache" npm pack --dry-run --json) \
      >"${out}/logs/npm-pack-${package}.json" 2>"${out}/logs/npm-pack-${package}.err"
    pack_exit=$?
    if [ "${pack_exit}" -ne 0 ]; then
      note "npm pack --dry-run failed for ${package}: exit ${pack_exit}"
      pack_bad=$((pack_bad + 1))
      continue
    fi
    packed=$((packed + 1))
    if grep -q "${proxy_name}" "${out}/logs/npm-pack-${package}.json"; then
      note "npm package ${package} would ship ${proxy_name}"
      pack_bad=$((pack_bad + 1))
    fi
  done
  for name in ${shipped_binaries}; do
    if ! grep -q "\"path\": \"${name}\"" "${out}/logs/npm-pack-binary-linux-x64-gnu.json"; then
      note "binary-linux-x64-gnu would not ship the ${name} binary"
      pack_bad=$((pack_bad + 1))
    fi
  done
  measure npm_packages_packed "${packed}"
  verdict=1
  if [ "${packed}" -eq 6 ] && [ "${pack_bad}" -eq 0 ]; then verdict=0; fi
  check npm-pack-dry-run-all-6 "${verdict}" "packed ${packed} of 6, ${pack_bad} defects"
  packed_size="$(packed_file_size "${out}/logs/npm-pack-napl-lang.json" package.json)"
  verdict=1
  if [ -n "${packed_size}" ] && [ "${packed_size}" = "$(wc -c <"${manifest}" | tr -d '[:space:]')" ]; then verdict=0; fi
  check napl-lang-packs-pinned-manifest "${verdict}" "npm pack lists package.json at ${packed_size:-no} bytes, the pinned copy has $(wc -c <"${manifest}" | tr -d '[:space:]')"

  packed_commands
  smoke_binary "${staged}"

  finish '"packages":6,"workspace_specifiers_packed":0,"provider_hits":0,"usage_proxy_files":0,"version_exit":0,"init_exit":0'
}

resolve_ref() {
  gh api --method GET "repos/$1/commits" -f sha="$2" -f per_page=1 --jq '.[0].sha' 2>"${out}/logs/resolve-ref.err"
}

is_sha() {
  printf '%s' "$1" | grep -qE '^[0-9a-f]{40}$'
}

origin_repo() {
  git -C "${root}" remote get-url origin 2>/dev/null | sed -E 's#.*github\.com[:/]##; s#\.git$##; s#/+$##'
}

check_workflow_at() {
  gh api --method GET "repos/$1/contents/.github/workflows/release.yml" -f ref="$2" -H 'Accept: application/vnd.github.raw' \
    >"${out}/logs/release.yml" 2>"${out}/logs/release.yml.err"
  verdict=$?
  check fetch-sha-workflow "${verdict}" "see ${out}/logs/release.yml.err"
  [ "${verdict}" -eq 0 ] || finish ''
  check_guards "${out}/logs/release.yml"
  check sha-publish-steps-guarded $?
  check_structure "${out}/logs/release.yml"
  check sha-workflow-structure $?
  check_dispatch_default "${out}/logs/release.yml"
  check sha-dispatch-default-true $?
  check_publish_pins "${out}/logs/release.yml"
  check sha-publish-pins-workspace-deps $?
  if [ -n "${failures}" ]; then
    note "refusing to dispatch: the workflow at $2 fails the static guard"
    finish ''
  fi
}

run_dispatch() {
  ref="$1"
  repo="$2"
  approved="$3"
  if [ -n "${approved}" ]; then prepare_out dispatch; else prepare_out dispatch-plan; fi
  require_tools gh git node awk find cmp sh sed
  if ! gh auth status >/dev/null 2>&1; then
    cannot_decide 'tool-absent:gh-auth' ''
  fi

  case "${ref}" in
    '' | -*)
      note "refusing ref '${ref}'"
      exit 2
      ;;
  esac
  if ! git check-ref-format "refs/heads/${ref}" >/dev/null 2>&1; then
    note "refusing ref '${ref}': not a legal ref name"
    exit 2
  fi
  if [ -n "${approved}" ] && ! is_sha "${approved}"; then
    note "refusing --sha '${approved}': not a 40-character lowercase hex commit SHA"
    exit 2
  fi

  origin="$(origin_repo || true)"
  verdict=1
  if [ -n "${origin}" ] && [ "${origin}" = "${repo}" ]; then verdict=0; fi
  check repo-is-origin "${verdict}" "--repo ${repo}, origin ${origin:-<unresolved>}: dispatch and attestation verification name the repository origin points at (Z-9.1)"
  [ "${verdict}" -eq 0 ] || finish ''

  resolved="$(resolve_ref "${repo}" "${ref}" || true)"
  verdict=1
  if is_sha "${resolved}"; then verdict=0; fi
  check resolve-ref-to-sha "${verdict}" "see ${out}/logs/resolve-ref.err"
  [ "${verdict}" -eq 0 ] || finish ''
  note "ref ${ref} in ${repo} resolved to ${resolved}"
  printf 'resolved-sha %s\n' "${resolved}"

  if [ -z "${approved}" ]; then
    sut_rev="${resolved}"
    check_workflow_at "${repo}" "${resolved}"
    printf 'approve: bash scripts/verify/release-dryrun.sh --dispatch %s --repo %s --sha %s\n' "${ref}" "${repo}" "${resolved}"
    printf 'dispatches: gh workflow run release.yml --repo %s --ref %s -f dry_run=true\n' "${repo}" "${ref}"
    finish '"resolved-sha":"40-hex","dispatched":"nothing"'
  fi

  sut_rev="${approved}"
  verdict=1
  if [ "${resolved}" = "${approved}" ]; then verdict=0; fi
  check ref-at-approved-sha "${verdict}" "${ref} now resolves to ${resolved}, approved ${approved}: re-run --plan and approve again"
  [ "${verdict}" -eq 0 ] || finish ''
  check_workflow_at "${repo}" "${approved}"
  before="$(gh run list --repo "${repo}" --workflow release.yml --limit 200 --json databaseId --jq '.[].databaseId' 2>/dev/null || true)"

  note "dispatching release.yml at ${ref} (approved ${approved}) in ${repo} with dry_run=true"
  printf 'dispatching-ref %s approved-sha %s\n' "${ref}" "${approved}"
  gh workflow run release.yml --repo "${repo}" --ref "${ref}" -f dry_run=true >"${out}/logs/dispatch.log" 2>&1
  verdict=$?
  check dispatch-accepted "${verdict}" "see ${out}/logs/dispatch.log"
  [ "${verdict}" -eq 0 ] || finish ''

  run_id=''
  tries=0
  while [ -z "${run_id}" ] && [ "${tries}" -lt 60 ]; do
    sleep 5
    tries=$((tries + 1))
    candidates="$(gh run list --repo "${repo}" --workflow release.yml --event workflow_dispatch \
      --limit 20 --json databaseId --jq '.[].databaseId' 2>/dev/null || true)"
    for candidate in ${candidates}; do
      if ! printf '%s\n' "${before}" | grep -qx "${candidate}"; then
        run_id="${candidate}"
        break
      fi
    done
  done
  if [ -z "${run_id}" ]; then
    record run-found fail 'no new workflow_dispatch run appeared within 5 minutes'
    finish ''
  fi
  record run-found pass
  note "run ${run_id}: https://github.com/${repo}/actions/runs/${run_id}"
  printf '%s\n' "${run_id}" >"${out}/logs/run-id.txt"

  run_sha="$(gh run view "${run_id}" --repo "${repo}" --json headSha --jq '.headSha' 2>/dev/null || true)"
  verdict=1
  if [ "${run_sha}" = "${approved}" ]; then verdict=0; fi
  check run-head-is-approved-sha "${verdict}" "run ${run_id} head ${run_sha:-<unreadable>}, approved ${approved}: the guard was read from a different commit, inspect the run, this script never cancels it"
  [ "${verdict}" -eq 0 ] || finish ''

  gh run watch "${run_id}" --repo "${repo}" --exit-status --interval 30 >"${out}/logs/watch.log" 2>&1
  measure watch_exit "$?"

  gh run view "${run_id}" --repo "${repo}" --json headSha,jobs >"${out}/logs/run.json" 2>&1

  jobs="$(gh run view "${run_id}" --repo "${repo}" --json jobs --jq '.jobs[] | "\(.name)|\(.conclusion)"' 2>/dev/null || true)"
  printf '%s\n' "${jobs}" >"${out}/logs/jobs.txt"
  green=0
  for suffix in ${build_jobs}; do
    if printf '%s\n' "${jobs}" | grep -qx "Build ${suffix}|success"; then green=$((green + 1)); fi
  done
  measure targets_green "${green}"
  verdict=1
  [ "${green}" -eq 5 ] && verdict=0
  check five-targets-green "${verdict}" "${green} of 5, see ${out}/logs/jobs.txt"
  printf '%s\n' "${jobs}" | grep -qx 'Attest binaries|success'
  check attest-job-green $?
  verdict=0
  printf '%s\n' "${jobs}" | grep -qx 'Publish npm packages|skipped' || verdict=1
  printf '%s\n' "${jobs}" | grep -qx 'GitHub Release|skipped' || verdict=1
  check publish-and-release-skipped "${verdict}" "see ${out}/logs/jobs.txt"

  gh run view "${run_id}" --repo "${repo}" --log >"${out}/logs/run.log" 2>&1
  notarization=0
  for suffix in darwin-arm64 darwin-x64; do
    if grep -F "Build ${suffix}" "${out}/logs/run.log" | grep -qF -e "${skipped_line}" -e 'notarized: dist/'; then
      notarization=$((notarization + 1))
    fi
  done
  measure notarization_skipped_lines "$(grep -cF "${skipped_line}" "${out}/logs/run.log" || true)"
  verdict=1
  [ "${notarization}" -eq 2 ] && verdict=0
  check notarization-step-reported "${verdict}" "${notarization} of 2 macOS jobs printed '${skipped_line}' or notarized"

  rm -rf "${out}/artifacts"
  gh run download "${run_id}" --repo "${repo}" -D "${out}/artifacts" >"${out}/logs/download.log" 2>&1
  check download-assets $? "see ${out}/logs/download.log"
  present=0
  for triple in ${all_targets}; do
    for name in ${shipped_binaries}; do
      asset_name="${name}-${triple}$(binary_ext "${triple}")"
      if [ -n "$(find "${out}/artifacts" -type f -name "${asset_name}" | head -1)" ]; then present=$((present + 1)); fi
    done
  done
  measure assets_present "${present}"
  verdict=1
  [ "${present}" -eq 10 ] && verdict=0
  check ten-assets-present "${verdict}"

  scan_paths "${out}/artifacts"
  measure asset_files "${scanned}"
  measure provider_hits "${provider_total}"
  check assets-have-no-usage-proxy "${proxy_files}"
  check assets-name-no-provider "${provider_total}"

  attested=0
  for triple in ${all_targets}; do
    for name in ${shipped_binaries}; do
      asset="$(find "${out}/artifacts" -type f -name "${name}-${triple}$(binary_ext "${triple}")" | head -1)"
      [ -n "${asset}" ] || continue
      gh attestation verify "${asset}" --repo "${repo}" >"${out}/logs/attestation-${name}-${triple}.log" 2>&1
      verify_exit=$?
      case " ${linux_targets} " in
        *" ${triple} "*) check "attestation-verify-${name}-${triple}" "${verify_exit}" "see ${out}/logs/attestation-${name}-${triple}.log" ;;
        *) measure "attestation_exit_${name}-${triple}" "${verify_exit}" ;;
      esac
      [ "${verify_exit}" -eq 0 ] && attested=$((attested + 1))
    done
  done
  measure attestations_verified "${attested}"

  linux_asset="$(find "${out}/artifacts" -type f -name "napl-${host_triple}" | head -1)"
  linux_sync_asset="$(find "${out}/artifacts" -type f -name "napl-sync-${host_triple}" | head -1)"
  if [ "$(uname -s)" != 'Linux' ] || [ "$(uname -m)" != 'x86_64' ] || [ -z "${linux_asset}" ] || [ -z "${linux_sync_asset}" ]; then
    if [ -n "${linux_asset}" ] && [ -n "${linux_sync_asset}" ] && [ -z "${failures}" ]; then
      cannot_decide "host:$(uname -s)-$(uname -m)" ''
    fi
    record smoke-on-host fail "the Linux x86-64 smoke needs a Linux x86-64 host and both assets"
    finish ''
  fi
  rm -rf "${out}/dist"
  mkdir -p "${out}/dist"
  cp "${linux_asset}" "${out}/dist/napl-${host_triple}"
  cp "${linux_sync_asset}" "${out}/dist/napl-sync-${host_triple}"
  chmod +x "${out}/dist/napl-${host_triple}" "${out}/dist/napl-sync-${host_triple}"
  sut_bin="${out}/dist/napl-${host_triple}"
  smoke_binary "${sut_bin}"

  finish '"targets_green":5,"linux_attestations":4,"publish_jobs":"skipped","provider_hits":0,"usage_proxy_files":0'
}

run_scan() {
  require_tools grep find wc
  for path in "$@"; do
    if [ ! -e "${path}" ]; then
      note "no such path: ${path}"
      exit 2
    fi
  done
  scan_paths "$@"
  measure files "${scanned}"
  measure provider_hits "${provider_total}"
  verdict=1
  [ "${scanned}" -gt 0 ] && verdict=0
  check scanned-at-least-one-file "${verdict}"
  check no-usage-proxy-file "${proxy_files}"
  check no-provider-name "${provider_total}"
  if [ -z "${failures}" ] && [ "${unread}" -gt 0 ]; then
    cannot_decide "infra: ${unread} files could not be read" ''
  fi
  finish '"provider_hits":0,"usage_proxy_files":0'
}

run_pin() {
  require_tools node grep
  if [ ! -f "$1/package.json" ]; then
    note "no package.json in $1"
    exit 2
  fi
  pinned="$(pin_workspace_deps "$1")"
  pin_exit=$?
  remaining="$(workspace_specifiers "$1/package.json")"
  measure workspace_specifiers_pinned "${pinned:-null}"
  measure workspace_specifiers_left "${remaining:-null}"
  verdict=1
  if [ "${pin_exit}" -eq 0 ] && [ "${remaining}" = '0' ]; then verdict=0; fi
  check no-workspace-specifier-left "${verdict}" "pin exit ${pin_exit}, ${remaining:-unreadable} workspace: specifiers left in $1/package.json"
  finish '"workspace_specifiers_left":0'
}

main() {
  [ "$#" -ge 1 ] || usage
  mode="$1"
  shift
  ref=''
  repo="${GH_REPO:-}"
  approved=''
  plan=0
  case "${mode}" in
    --scan)
      [ "$#" -ge 1 ] || usage
      run_scan "$@"
      ;;
    --pin-workspace-deps)
      [ "$#" -eq 1 ] || usage
      run_pin "$1"
      ;;
    --dispatch)
      [ "$#" -ge 1 ] || usage
      ref="$1"
      shift
      ;;
    --self-test | --local) ;;
    -h | --help) usage ;;
    *) usage ;;
  esac
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --out)
        [ "$#" -ge 2 ] || usage
        out="$2"
        shift 2
        ;;
      --repo)
        [ "${mode}" = '--dispatch' ] && [ "$#" -ge 2 ] || usage
        repo="$2"
        shift 2
        ;;
      --sha)
        [ "${mode}" = '--dispatch' ] && [ "$#" -ge 2 ] || usage
        approved="$2"
        shift 2
        ;;
      --plan)
        [ "${mode}" = '--dispatch' ] || usage
        plan=1
        shift
        ;;
      *) usage ;;
    esac
  done
  case "${mode}" in
    --self-test) run_self_test ;;
    --local) run_local ;;
    --dispatch)
      [ -n "${repo}" ] || usage
      if [ "${plan}" -eq 1 ] && [ -z "${approved}" ]; then
        run_dispatch "${ref}" "${repo}" ''
      fi
      if [ "${plan}" -eq 0 ] && [ -n "${approved}" ]; then
        run_dispatch "${ref}" "${repo}" "${approved}"
      fi
      note '--dispatch needs exactly one of --plan (resolve and print the SHA to approve) or --sha <approved SHA>'
      usage
      ;;
  esac
}

main "$@"
