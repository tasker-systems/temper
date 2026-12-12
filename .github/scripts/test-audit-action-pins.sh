#!/usr/bin/env bash
# test-audit-action-pins.sh — prove audit-action-pins.sh can fail, and fails for the reason each
# fixture breaks; and that the sanctioned forms pass.
#
# Every fixture is a synthetic tree in a temp dir; nothing here reads or touches the real tree
# except the first case, which runs the guard against it as-is.
#
# Usage: bash .github/scripts/test-audit-action-pins.sh

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
GUARD="${SCRIPT_DIR}/audit-action-pins.sh"
PASS=0
FAIL=0
SHA=3d3c42e5aac5ba805825da76410c181273ba90b1
DIGEST=sha256:0000000000000000000000000000000000000000000000000000000000000000

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

case_n=0
fixture() {
    case_n=$((case_n + 1))
    FIX="${TMP}/${case_n}"
    mkdir -p "${FIX}/.github/workflows"
}

# check <name> <expect: pass|fail> <needle-on-fail or ''> ; runs the guard over the current fixture
check() {
    local name="$1" expect="$2" needle="$3" out rc=0
    out="$(PIN_AUDIT_WORKFLOWS_DIR="${FIX}/.github/workflows" PIN_AUDIT_ACTIONS_ROOT="${FIX}" \
        bash "$GUARD" 2>&1)" || rc=$?
    if [ "$expect" = pass ] && [ "$rc" -eq 0 ]; then
        echo "  PASS: ${name}"; PASS=$((PASS + 1))
    elif [ "$expect" = fail ] && [ "$rc" -ne 0 ] && echo "$out" | grep -qF -- "$needle"; then
        echo "  PASS: ${name}"; PASS=$((PASS + 1))
    else
        echo "  FAIL: ${name} (expected ${expect}${needle:+ mentioning \"${needle}\"}, rc=${rc})"
        while IFS= read -r l; do printf '        %s\n' "$l"; done <<<"$out"
        FAIL=$((FAIL + 1))
    fi
}

echo "Running audit-action-pins.sh tests..."

# The real tree passes.
out_rc=0
bash "$GUARD" >/dev/null 2>&1 || out_rc=$?
if [ "$out_rc" -eq 0 ]; then
    echo "  PASS: the repository's own workflows and actions pass"; PASS=$((PASS + 1))
else
    echo "  FAIL: the repository's own workflows and actions do not pass"; FAIL=$((FAIL + 1))
fi

# The pair the guard exists for: the same action in an UNPRIVILEGED job, by tag and then by SHA.
# The privileged-only predecessor of this guard passed the first.
fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
permissions:
  contents: read
jobs:
  lint:
    steps:
      - uses: actions/checkout@${SHA} # v7.0.1
      - uses: taiki-e/install-action@v2.90.17
EOF
check "a tag ref in a contents: read job FAILS" fail "taiki-e/install-action@v2.90.17  — not pinned to a full commit SHA"

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
permissions:
  contents: read
jobs:
  lint:
    steps:
      - uses: actions/checkout@${SHA} # v7.0.1
      - uses: taiki-e/install-action@9f78f439ff4ba5688fff80825994fe9316579347 # v2.90.17
EOF
check "the same action pinned by SHA with a version trailer passes" pass ""

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - uses: dtolnay/rust-toolchain@stable
EOF
check "a branch ref FAILS" fail "dtolnay/rust-toolchain@stable"

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - uses: actions/checkout@3d3c42e # v7.0.1
EOF
check "an abbreviated SHA FAILS" fail "actions/checkout@3d3c42e"

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - uses: actions/checkout@${SHA}
EOF
check "a SHA pin with no trailer FAILS" fail "no \`# <version>\` trailer"

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - uses: actions/checkout@${SHA} # pinned
EOF
check "a SHA pin whose trailer is not a version FAILS (Dependabot cannot read it)" fail "no \`# <version>\` trailer"

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - uses: actions/checkout@${SHA} # 9 not a version
EOF
check "a SHA pin whose trailer has words after a number FAILS" fail "no \`# <version>\` trailer"

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - uses: actions/checkout@${SHA} # v7
      - uses: actions/setup-node@${SHA} # 7.2.0
      - uses: actions/cache@${SHA} # v5.0.0-rc.1
EOF
check "a major, an unprefixed semver and a prerelease trailer pass" pass ""

# Spellings of a `uses` key the line reader cannot parse fail closed, each beside a valid pin so the
# empty-scan check is not what reds them.
fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - uses: actions/checkout@${SHA} # v7.0.1
      - { uses: actions/setup-node@v7 }
EOF
check "a flow-mapping uses: FAILS as unreadable" fail "{ uses: actions/setup-node@v7 }  — a \`uses\` key in a form this guard cannot read"

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - uses: actions/checkout@${SHA} # v7.0.1
      - uses:
          actions/setup-node@v7
EOF
check "a uses: whose value is on the next line FAILS as unreadable" fail "a.yml:5  - uses:  — a \`uses\` key in a form this guard cannot read"

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - uses: actions/checkout@${SHA} # v7.0.1
      - {uses: actions/setup-node@v7}
EOF
check "a flow-mapping uses: with no space after the brace FAILS as unreadable" fail "{uses: actions/setup-node@v7}  — a \`uses\` key in a form this guard cannot read"

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - uses: actions/checkout@${SHA} # v7.0.1
      - "uses": actions/setup-node@v7
EOF
check "a quoted uses key FAILS as unreadable" fail "\"uses\": actions/setup-node@v7  — a \`uses\` key in a form this guard cannot read"

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - uses: actions/checkout@${SHA} # v7.0.1
      - uses: >-
          actions/setup-node@v7
EOF
check "a block-scalar uses: FAILS as unreadable" fail "uses: >-  — a \`uses\` key in a form this guard cannot read"

# The word in prose is not a key: a value, a trailing comment and a run: | script all pass.
fixture
cat > "${FIX}/.github/workflows/a.yml" <<'EOF'
jobs:
  build:
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
      - name: what uses: means
        run: echo "this step uses: nothing, {uses: x}"
      - run: make  # uses: foo
      - uses: taiki-e/install-action@9f78f439ff4ba5688fff80825994fe9316579347 # v2.90.17
        with: {tool: nextest}  # {uses: x} would be the flow spelling
      - name: Write a workflow
        run: |
          cat > generated.yml <<YML
          steps:
            - uses: actions/setup-node@v7
            - { uses: actions/cache@v4 }
          YML
      - run: >-
          echo uses: folded
EOF
check "uses: in a value, a trailing comment (even on a flow line) or a run: block scalar passes" pass ""

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - name: Quoted
        uses: "actions/checkout@${SHA}" # v7.0.1
      # - uses: actions/checkout@v7   (a commented-out step is not a reference)
      - uses: ./.github/actions/local
EOF
mkdir -p "${FIX}/.github/actions/local"
printf 'runs:\n  using: composite\n  steps:\n    - run: true\n      shell: bash\n' > "${FIX}/.github/actions/local/action.yml"
check "a quoted SHA pin, a commented-out tag ref and a local action pass" pass ""

fixture
mkdir -p "${FIX}/.github/actions/unused"
cat > "${FIX}/.github/actions/unused/action.yml" <<EOF
runs:
  using: composite
  steps:
    - uses: actions/cache@v4
EOF
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - uses: actions/checkout@${SHA} # v7.0.1
EOF
check "a tag ref in a composite action no workflow calls FAILS" fail "actions/cache@v4"

fixture
mkdir -p "${FIX}/tools/ci/setup"
cat > "${FIX}/tools/ci/setup/action.yml" <<EOF
runs:
  using: composite
  steps:
    - uses: Swatinem/rust-cache@v2
EOF
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - uses: actions/checkout@${SHA} # v7.0.1
      - uses: ./tools/ci/setup
EOF
check "a tag ref in a composite action outside .github/actions is followed and FAILS" fail "Swatinem/rust-cache@v2"

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - uses: actions/checkout@${SHA} # v7.0.1
      - uses: ./.github/actions/missing
EOF
check "a local action with no action.yml FAILS" fail "local action has no action.yml"

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  call:
    uses: other-org/shared/.github/workflows/build.yml@main
EOF
check "a reusable workflow in another repository by branch FAILS" fail "other-org/shared/.github/workflows/build.yml@main"

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  call:
    uses: other-org/shared/.github/workflows/build.yml@${SHA} # v1.2.0
  local:
    uses: ./.github/workflows/a.yml
EOF
check "a SHA-pinned remote reusable workflow and a local one pass" pass ""

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - uses: actions/checkout@${SHA} # v7.0.1
  call:
    uses: ./.github/workflows/missing.yml
EOF
check "a local reusable workflow that does not exist FAILS" fail "./.github/workflows/missing.yml  — local workflow not found"

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - uses: docker://alpine:3.20
EOF
check "a docker image by tag FAILS" fail "docker image not pinned by sha256 digest"

fixture
cat > "${FIX}/.github/workflows/a.yaml" <<EOF
jobs:
  build:
    steps:
      - uses: docker://alpine@${DIGEST}
EOF
check "a docker image by digest passes (and .yaml is scanned)" pass ""

fixture
cat > "${FIX}/.github/workflows/a.yaml" <<EOF
jobs:
  build:
    steps:
      - uses: actions/setup-node@v7
EOF
check "a tag ref in a .yaml workflow FAILS" fail "actions/setup-node@v7"

fixture
cat > "${FIX}/.github/workflows/a.yml" <<EOF
jobs:
  build:
    steps:
      - run: echo nothing external
EOF
check "no external uses: anywhere FAILS (the scan stopped seeing them)" fail "a scan that finds"

echo ""
echo "Results: ${PASS} passed, ${FAIL} failed (total: $((PASS + FAIL)))"
[ "$FAIL" -eq 0 ]
