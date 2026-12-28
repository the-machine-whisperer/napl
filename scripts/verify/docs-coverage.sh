#!/usr/bin/env bash
set -u

SELF_DIR=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$SELF_DIR/../.." && pwd)

usage() {
  printf '%s\n' 'usage: NAPL_BIN=<napl> [NAPL_REV=<sha>] [DOCS_BUILD_TIMEOUT=<seconds>] docs-coverage.sh' >&2
}

case ${1-} in
  '') ;;
  -h | --help)
    usage
    exit 0
    ;;
  *)
    printf 'docs-coverage.sh: unknown argument: %s\n' "$1" >&2
    usage
    exit 2
    ;;
esac

NAPL=${NAPL_BIN-}
BUILD_TIMEOUT=${DOCS_BUILD_TIMEOUT-900}
case $BUILD_TIMEOUT in
  '' | *[!0-9]*)
    usage
    exit 2
    ;;
esac

GAPS=0
MISSING=0
PAGES=0
LINKS=0
BROKEN=0
BUILD_SECONDS=null
BLOCKED=false
NOT_COVERED='["external links (they need the network)","whether the commands and claims of a page are still true"]'

json_str() {
  printf '%s' "$1" | tr -d '\n\r\t' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'
}

finish() {
  status=$1
  reason=$2
  if [ -n "$reason" ]; then
    reason="\"$(json_str "$reason")\""
  else
    reason=null
  fi
  bin=null
  [ -z "$NAPL" ] || bin="\"$(json_str "$NAPL")\""
  rev=null
  [ -z "${NAPL_REV-}" ] || rev="\"$(json_str "$NAPL_REV")\""
  printf '{"v":1,"rig":"V-47","status":"%s","reason":%s,"metrics":{"gapTypes":%s,"missing":%s,"builtPages":%s,"internalLinks":%s,"brokenLinks":%s,"buildSeconds":%s,"networkBlocked":%s,"notCovered":%s},"thresholds":{"missing":0,"brokenLinks":0},"sut":{"bin":%s,"rev":%s},"seed":null}\n' \
    "$status" "$reason" "$GAPS" "$MISSING" "$PAGES" "$LINKS" "$BROKEN" "$BUILD_SECONDS" "$BLOCKED" "$NOT_COVERED" "$bin" "$rev"
  case $status in
    pass) exit 0 ;;
    fail) exit 1 ;;
    *) exit 3 ;;
  esac
}

[ -n "$NAPL" ] && [ -x "$NAPL" ] || finish cannot-decide 'sut-absent'
NAPL=$(cd "$(dirname "$NAPL")" && pwd)/$(basename "$NAPL")
for tool in git python3 node tar timeout find; do
  command -v "$tool" >/dev/null 2>&1 || finish cannot-decide "tool-absent:$tool"
done

WORK=$(mktemp -d) || finish cannot-decide 'infra: no scratch directory'
trap 'rm -rf -- "${WORK:?}"' EXIT

cat >"$WORK/coverage.py" <<'PY'
import json, pathlib, re, sys

root = pathlib.Path(sys.argv[1])
docs = pathlib.Path(sys.argv[2])
routes_out = pathlib.Path(sys.argv[3])
PAGES = [
    ("agents", "Claude Code", "napl review"),
    ("agents", "Codex", "/hooks"),
    ("agents", "Cursor", "napl"),
    ("agents", "Copilot", "napl"),
    ("agents", "Anything else", "napl mcp"),
    ("first-session", "Set up", "napl"),
    ("first-session", "The session", ""),
    ("spec-as-source", "Land the first version", "napl"),
    ("spec-as-source", "Ask for a change", ""),
    ("teams", "Git hooks", "napl init --git-hooks"),
    ("teams", "CI checks", ""),
    ("migrating", "For a team", ""),
    ("data-flow", "What stays on your machine", ""),
    ("data-flow", "What goes into git", ""),
]


def sections(path):
    found = []
    fence = None
    for line in path.read_text().splitlines():
        mark = re.match(r"\s*(```+|~~~+)", line)
        if mark:
            if fence is None:
                fence = mark[1]
            elif mark[1].startswith(fence):
                fence = None
        head = None if fence else re.match(r"(#{2,6})\s+(.*?)\s*$", line)
        if head:
            found.append({"level": len(head[1]), "title": head[2], "body": []})
            continue
        for index in range(len(found) - 1, -1, -1):
            if all(later["level"] > found[index]["level"] for later in found[index + 1 :]):
                found[index]["body"].append(line)
    return found


def constants():
    values = {}
    for source in root.glob("crates/*/src/**/*.rs"):
        for name, value in re.findall(r'const\s+([A-Z0-9_]+):\s*&str\s*=\s*"([^"]*)"\s*;', source.read_text()):
            values.setdefault(name, set()).add(value)
    return values


def gap_names(file, constant, values):
    text = (root / file).read_text()
    block = re.search(r"const %s: \[&str; (\d+)\] = \[(.*?)\];" % constant, text, re.S)
    if not block:
        raise ValueError("no list %s in %s" % (constant, file))
    entries = [entry.strip() for entry in block[2].split(",") if entry.strip()]
    if len(entries) != int(block[1]):
        raise ValueError("could not split %s in %s" % (constant, file))
    names = []
    for entry in entries:
        if entry.startswith('"'):
            names.append(entry.strip('"'))
            continue
        found = values.get(entry.split("::")[-1], set())
        if len(found) != 1:
            raise ValueError("cannot resolve %s in %s" % (entry, file))
        names.append(next(iter(found)))
    return [name for name in names if name != "other"]


try:
    values = constants()
    gaps = sorted(
        set(gap_names("crates/napl/src/stats.rs", "GAP_TYPES", values))
        | set(gap_names("crates/napl/src/doctor.rs", "DESCRIBABLE_GAPS", values))
    )
except (OSError, ValueError) as error:
    print("unreadable: %s" % error)
    sys.exit(3)

missing = []
meta = json.loads((docs / "meta.json").read_text())["pages"]
wanted = [(page, title, needle) for page, title, needle in PAGES]
wanted += [("troubleshooting", gap, "") for gap in gaps]
wanted += [("troubleshooting", title, "") for title in ("Hooks missing or untrusted", "A harness with less support")]
routes = {}
for page, title, needle in wanted:
    path = docs / (page + ".mdx")
    if not path.is_file() or page not in meta:
        missing.append("page %s (absent or not in meta.json), needed for %r" % (page, title))
        continue
    all_sections = sections(path)
    if page == "troubleshooting":
        inside = False
        kept = []
        for section in all_sections:
            if section["level"] == 2:
                inside = section["title"] == "Capture gaps"
            elif inside:
                kept.append(section)
        all_sections = kept
    matches = [s for s in all_sections if s["title"] == title]
    if not matches:
        missing.append("section %r on %s" % (title, page))
        continue
    body = "\n".join(matches[0]["body"]).strip()
    if not body or needle not in body:
        missing.append("section %r on %s is empty or does not mention %r" % (title, page, needle))
        continue
    anchor = re.sub(r"[^a-z0-9 _-]", "", title.lower()).replace(" ", "-")
    routes.setdefault("/docs/" + page, []).append(anchor)

routes_out.write_text(json.dumps(routes))
print("gaps=%d" % len(gaps))
for item in missing:
    print("missing: %s" % item)
sys.exit(1 if missing else 0)
PY

cat >"$WORK/links.py" <<'PY'
import json, pathlib, sys, urllib.parse
from html.parser import HTMLParser

root = pathlib.Path(sys.argv[1])
required = json.loads(pathlib.Path(sys.argv[2]).read_text())


class Page(HTMLParser):
    def __init__(self):
        super().__init__()
        self.links = []
        self.ids = set()

    def handle_starttag(self, tag, attrs):
        found = dict(attrs)
        if found.get("id"):
            self.ids.add(found["id"])
        if tag in ("a", "link", "script", "img"):
            value = found.get("href") or found.get("src")
            if value:
                self.links.append(value)


pages = {}
for file in root.rglob("*.html"):
    relative = "/" + file.relative_to(root).as_posix()
    if relative.endswith("/index.html"):
        route = relative[: -len("/index.html")] or "/"
    else:
        route = relative[: -len(".html")]
    page = Page()
    page.feed(file.read_text())
    pages[route] = page
files = {"/" + file.relative_to(root).as_posix() for file in root.rglob("*") if file.is_file()}
broken = []
total = 0
for route, page in sorted(pages.items()):
    for value in page.links:
        url = urllib.parse.urlsplit(value)
        if url.scheme or url.netloc:
            continue
        total += 1
        target = urllib.parse.unquote(urllib.parse.urljoin(route, url.path)) if url.path else route
        target = target.rstrip("/") or "/"
        if target in pages:
            if url.fragment and urllib.parse.unquote(url.fragment) not in pages[target].ids:
                broken.append("%s links to a missing anchor %s#%s" % (route, target, url.fragment))
        elif target not in files:
            broken.append("%s links to a missing page %s" % (route, target))
for route, anchors in required.items():
    if route not in pages:
        broken.append("required page was not built: " + route)
        continue
    for anchor in anchors:
        if anchor not in pages[route].ids:
            broken.append("required section was not built: %s#%s" % (route, anchor))
print("pages=%d" % len(pages))
print("links=%d" % total)
print("broken=%d" % len(broken))
for item in broken[:50]:
    print("broken: %s" % item)
if not total:
    sys.exit(3)
sys.exit(1 if broken else 0)
PY

CONTENT="$ROOT/apps/site/content/docs"

coverage() {
  python3 -I "$WORK/coverage.py" "$ROOT" "$1" "$2"
}

mkdir -p "$WORK/control-content"
for file in "$CONTENT"/*; do
  [ "$(basename "$file")" = data-flow.mdx ] || cp "$file" "$WORK/control-content/"
done
sed -i 's/^### gate-bypassed$/### planted-fault/' "$WORK/control-content/troubleshooting.mdx"
coverage "$WORK/control-content" "$WORK/control-routes.json" >"$WORK/control-coverage.log"
code=$?
if [ "$code" -ne 1 ] || ! grep -q 'missing: page data-flow' "$WORK/control-coverage.log" || ! grep -q "missing: section 'gate-bypassed'" "$WORK/control-coverage.log"; then
  cat "$WORK/control-coverage.log" >&2
  finish cannot-decide 'infra: the planted missing page and section were not reported'
fi
printf 'control=coverage flagged the planted missing page and gap section\n'

coverage "$CONTENT" "$WORK/routes.json" >"$WORK/coverage.log"
code=$?
cat "$WORK/coverage.log"
[ "$code" -ne 3 ] || finish cannot-decide "infra: $(head -n 1 "$WORK/coverage.log")"
GAPS=$(sed -n 's/^gaps=//p' "$WORK/coverage.log")
[ -n "$GAPS" ] && [ "$GAPS" -gt 0 ] || finish cannot-decide 'vacuous-run'
MISSING=$(grep -c '^missing:' "$WORK/coverage.log")
COVERAGE_REASON=""
[ "$MISSING" -eq 0 ] || COVERAGE_REASON="$MISSING required page(s) or section(s) missing"

undecided() {
  [ -z "$COVERAGE_REASON" ] || finish fail "$COVERAGE_REASON; the site was not built: $1"
  finish cannot-decide "$1"
}

[ -x "$ROOT/apps/site/node_modules/.bin/vite" ] || undecided 'tool-absent:vite (run pnpm install first)'
[ -x "$ROOT/apps/site/node_modules/.bin/fumadocs-mdx" ] || undecided 'tool-absent:fumadocs-mdx (run pnpm install first)'

SRC="$WORK/src"
mkdir -p "$SRC"
(cd "$ROOT" && git ls-files -z --cached --others --exclude-standard) >"$WORK/files" || undecided 'infra: git could not list the checkout'
tar -C "$ROOT" --ignore-failed-read --null -T "$WORK/files" -cf - 2>/dev/null | tar -C "$SRC" -xf - || undecided 'infra: could not copy the checkout'
copy=-a
! ln "$ROOT/package.json" "$WORK/link-probe" 2>/dev/null || copy=-al
while IFS= read -r -d '' modules; do
  mkdir -p "$SRC/$(dirname "$modules")"
  cp "$copy" "$ROOT/$modules" "$SRC/$(dirname "$modules")/" || undecided 'infra: could not copy node_modules'
done < <(cd "$ROOT" && find . \( -path ./.claude -o -path ./target -o -path ./.git \) -prune -o -name node_modules -type d -prune -print0)

cat >"$WORK/build.sh" <<'EOF'
set -eu
script() {
  cd "$1/$2"
  body=$(node -p 'require("./package.json").scripts.build')
  PATH="$1/$2/node_modules/.bin:$1/node_modules/.bin:$PATH" sh -c "$body"
}
script "$1" packages/napl-sdk
cd "$1/apps/site"
node_modules/.bin/fumadocs-mdx
script "$1" apps/site
EOF

ISOLATE=()
if command -v unshare >/dev/null 2>&1 && command -v ip >/dev/null 2>&1 && unshare --map-root-user --net ip link set lo up 2>/dev/null; then
  ISOLATE=(unshare --map-root-user --net sh -c 'ip link set lo up && exec "$@"' sh)
  BLOCKED=true
fi

started=$(date +%s)
CI=true NAPL_BIN="$NAPL" NODE_OPTIONS=--experimental-strip-types \
  "${ISOLATE[@]}" timeout "$BUILD_TIMEOUT" sh "$WORK/build.sh" "$SRC" >"$WORK/build.log" 2>&1
code=$?
BUILD_SECONDS=$(($(date +%s) - started))
if [ "$code" -ne 0 ]; then
  tail -n 60 "$WORK/build.log" >&2
  [ "$code" -ne 124 ] || undecided "infra: the site build did not finish within ${BUILD_TIMEOUT}s"
  finish fail "the docs site does not build (exit $code)${COVERAGE_REASON:+; $COVERAGE_REASON}"
fi
printf 'build=ok seconds=%s\n' "$BUILD_SECONDS"

DIST="$SRC/apps/site/dist/client"
python3 -I "$WORK/links.py" "$DIST" "$WORK/routes.json" >"$WORK/links.log"
code=$?
cat "$WORK/links.log"
[ "$code" -ne 3 ] || finish cannot-decide 'vacuous-run: the built site has no internal link to check'
PAGES=$(sed -n 's/^pages=//p' "$WORK/links.log")
LINKS=$(sed -n 's/^links=//p' "$WORK/links.log")
BROKEN=$(sed -n 's/^broken=//p' "$WORK/links.log")
[ -n "$BROKEN" ] || finish cannot-decide 'infra: the link check did not finish'

mkdir -p "$DIST/rig-control"
printf '<a href="/docs/no-such-page">x</a><a href="/docs/troubleshooting#no-such-anchor">y</a>\n' >"$DIST/rig-control/index.html"
python3 -I "$WORK/links.py" "$DIST" "$WORK/routes.json" >"$WORK/control-links.log"
code=$?
if [ "$code" -ne 1 ] || ! grep -q 'missing page /docs/no-such-page' "$WORK/control-links.log" || ! grep -q 'no-such-anchor' "$WORK/control-links.log"; then
  finish cannot-decide 'infra: the planted broken links were not reported'
fi
printf 'control=links flagged the planted missing page and anchor\n'

[ -z "$COVERAGE_REASON" ] || finish fail "$COVERAGE_REASON; broken links: $BROKEN"
[ "$BROKEN" -eq 0 ] || finish fail "$BROKEN broken internal link(s) or unbuilt section(s)"
finish pass ''
