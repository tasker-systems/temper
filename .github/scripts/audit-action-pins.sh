#!/usr/bin/env bash
# audit-action-pins.sh — every external action is pinned to a full commit SHA (SC-GHA-1).
#
# WHY THIS EXISTS
# ---------------
# An action referenced by tag or branch can be repointed upstream (the `tj-actions/changed-files`
# class, March 2025) and then runs inside the job with everything the job holds: its token, the
# secrets in its env, the cache it can write, and the files it hands to later jobs. A full commit
# SHA cannot be repointed. A job that holds a write scope (`id-token`, `attestations`,
# `contents`, `actions`, `packages`) is the sharpest case, but a read-only job is not harmless:
# it can poison the Actions cache a later job restores, or leak a secret passed to a step.
#
# This guard began scoped to privileged jobs only, so a tag ref in a `contents: read` job passed
# by design: `taiki-e/install-action@v2.90.17` sat in three unprivileged jobs, and 50 tag or branch
# refs in all, under a green tick. The rule is now the baseline's: every external `uses:`.
#
# WHAT IS CHECKED
# ---------------
# Every `uses:` line in .github/workflows/*.yml|*.yaml and in every composite action under
# .github/actions/*/action.yml|action.yaml, whatever the job's permissions:
#   * `owner/repo[/path]@<40-hex SHA>` with a `# <version>` trailer (`# v4`, `# v7.0.1`): the
#     tag the SHA was taken from. Dependabot's github-actions lane reads that trailer to find the
#     release and rewrites the SHA and the trailer together;
#   * a reusable workflow in another repository is the same: `owner/repo/.github/workflows/x.yml@<SHA>`;
#   * `docker://image@sha256:<64-hex>` — a digest; no trailer is required, since a digest names an
#     image, not a release. `docker://image:tag` fails;
#   * a local `./…` reference is this repository's own code at the same commit, so it is not pinned.
#     It must resolve: `./.github/workflows/<file>` to a workflow file here (scanned anyway), and any
#     other `./<dir>` to a directory with an action.yml, which is then scanned too (so a composite
#     action outside .github/actions is not a blind spot). One that resolves to nothing fails.
#
# The only spelling read is the one-line block form, `uses: <ref>` (a quoted ref has its quotes
# stripped). Any other line carrying a `uses` key fails as unreadable rather than passing unseen: a
# flow mapping (`- { uses: x@v1 }`), a value on the next line, a quoted key (`"uses": x@v1`), and a
# block scalar, anchor or alias in place of the ref.
#
# The trailer must name a version: `# v7`, `# v7.0.1`, `# 1.2.3`, `# v1.0.0-rc.1`, and nothing
# after it. `# pinned` or `# 9 because` fails.
#
# There is no exception list. A ref with no release to pin (a branch such as
# `dtolnay/rust-toolchain@stable`) is replaced, not excepted: .github/actions/rust-toolchain is the
# replacement for that one.
#
# A scan that finds no external `uses:` at all fails rather than passing (TW-3): there are dozens
# today, so zero means the scan stopped seeing them.
#
# NOT CHECKED, stated so a green tick is not read as covering it:
#   * that the trailer names the release the SHA really came from. Only its shape is checked; the
#     SHA is what runs;
#   * images that are not `uses:` refs: a job's `container:` or `services:` image, and a
#     docker action's `runs.image`. The Postgres service images are tag refs today;
#   * what a pinned action does at run time: one that downloads a binary or runs `npm install`
#     fetches whatever its own pins resolve to (SC-IN-1);
#   * a `uses` key in YAML's explicit-key form (`? uses` on one line, `: <ref>` on the next): no
#     line carries `uses:`, so it is not seen at all;
#   * the text of a block scalar (a `run: |` script) and of a value or trailing comment is not read
#     for `uses`: a heredoc that prints `- uses: x@v1` is text, not a step;
#   * workflows outside .github/workflows, such as the projected .conventions/baseline tree, which
#     GitHub does not run.
#
# Usage: bash .github/scripts/audit-action-pins.sh
# The two directory variables exist for test-audit-action-pins.sh's fixtures; nothing else sets
# them.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
WORKFLOWS_DIR="${PIN_AUDIT_WORKFLOWS_DIR:-${REPO_ROOT}/.github/workflows}"
ACTIONS_ROOT="${PIN_AUDIT_ACTIONS_ROOT:-${REPO_ROOT}}"

exec python3 - "$WORKFLOWS_DIR" "$ACTIONS_ROOT" <<'PY'
import os, re, sys, glob

workflows_dir, actions_root = sys.argv[1], sys.argv[2]
USES = re.compile(r'^\s*(?:-\s+)?uses:\s*([^\s#]+)\s*(#.*)?$')
SHA_REF = re.compile(r'^[A-Za-z0-9_.-]+/[A-Za-z0-9_./-]+@[0-9a-f]{40}$')
DIGEST = re.compile(r'^docker://\S+@sha256:[0-9a-f]{64}$')
TRAILER = re.compile(r'^#\s*v?\d+(\.\d+){0,2}(-[0-9A-Za-z.-]+)?\s*$')
# A `uses` key in a KEY position, bare or quoted: at the start of a line or a sequence item, or
# inside a flow collection that opens a line's value. The word in a value (`name: what uses: means`)
# or a trailing comment is prose, not a key.
KEY_USES = re.compile(r'''^\s*(?:-\s+)*["']?uses["']?\s*:''')
FLOW_VALUE = re.compile(r'''^\s*(?:-\s+)*(?:[^\s:#{}\[\],]+\s*:\s+)?[{\[]''')
FLOW_USES = re.compile(r'''[{,]\s*["']?uses["']?\s*:''')
# A key whose value is a block scalar (`run: |`, `script: >-`): its content lines are text, not YAML.
BLOCK_SCALAR = re.compile(r'''^(\s*(?:-\s+)*)\S[^#]*?:\s*[|>][-+0-9]*\s*(?:#.*)?$''')
TRAILING_COMMENT = re.compile(r'\s#.*$')

def unreadable_uses(line):
    bare = TRAILING_COMMENT.sub('', line)
    return bool(KEY_USES.match(bare) or (FLOW_VALUE.match(bare) and FLOW_USES.search(bare)))
UNREADABLE_REF = ('>', '|', '{', '[', '*', '&', '!')

def action_file(directory):
    for name in ('action.yml', 'action.yaml'):
        f = os.path.join(directory, name)
        if os.path.isfile(f):
            return f
    return None

queue = sorted(glob.glob(os.path.join(workflows_dir, '*.yml')) + glob.glob(os.path.join(workflows_dir, '*.yaml')))
workflow_count = len(queue)
for d in sorted(glob.glob(os.path.join(actions_root, '.github', 'actions', '*'))):
    f = action_file(d)
    if f:
        queue.append(f)

seen, failures, external = set(), [], 0
while queue:
    path = os.path.realpath(queue.pop(0))
    if path in seen:
        continue
    seen.add(path)
    rel = os.path.relpath(path, os.getcwd())
    block = None  # the column a block scalar's key starts at, while inside its content
    for n, line in enumerate(open(path).read().split('\n'), 1):
        if block is not None:
            if not line.strip() or len(line) - len(line.lstrip(' ')) > block:
                continue
            block = None
        if line.lstrip().startswith('#'):
            continue
        b = BLOCK_SCALAR.match(line)
        if b:
            block = len(b.group(1))
        m = USES.match(line)
        if not m or m.group(1).startswith(UNREADABLE_REF):
            if unreadable_uses(line):
                failures.append(f'{rel}:{n}  {line.strip()}  — a `uses` key in a form this guard cannot read; '
                                'write it as `uses: <ref>` on one line')
            continue
        ref, comment = m.group(1).strip('\'"'), (m.group(2) or '').strip()
        where = f'{rel}:{n}  {ref}'
        if ref.startswith('./'):
            target = os.path.join(actions_root, ref[2:])
            if ref.startswith('./.github/workflows/'):
                if not os.path.isfile(target):
                    failures.append(f'{where}  — local workflow not found')
                continue
            f = action_file(target)
            if f is None:
                failures.append(f'{where}  — local action has no action.yml to check')
            else:
                queue.append(f)
            continue
        external += 1
        if ref.startswith('docker://'):
            if not DIGEST.match(ref):
                failures.append(f'{where}  — docker image not pinned by sha256 digest')
        elif not SHA_REF.match(ref):
            failures.append(f'{where}  — not pinned to a full commit SHA')
        elif not TRAILER.match(comment):
            failures.append(f'{where}  — SHA pin has no `# <version>` trailer naming the release it was taken from')

if workflow_count == 0 or external == 0:
    print(f'FAIL: found {workflow_count} workflow file(s) and {external} external uses: under {workflows_dir}.', file=sys.stderr)
    print('  Dozens exist today, so this means the scan stopped seeing them; a scan that finds', file=sys.stderr)
    print('  nothing must fail, not pass.', file=sys.stderr)
    sys.exit(1)

if failures:
    print('FAIL: an action is referenced by a ref that can be repointed upstream (SC-GHA-1):', file=sys.stderr)
    for x in failures:
        print('  ' + x, file=sys.stderr)
    print('', file=sys.stderr)
    print('  Pin each to the full commit SHA of a release, with its tag as the trailer:', file=sys.stderr)
    print('    uses: owner/repo@<40-hex sha> # vX.Y.Z', file=sys.stderr)
    print('  gh api repos/<owner>/<repo>/git/ref/tags/<tag> gives the SHA; an annotated tag needs one more', file=sys.stderr)
    print('  hop through git/tags/<sha>. A branch ref (e.g. dtolnay/rust-toolchain@stable) has no release', file=sys.stderr)
    print('  to pin: replace it (.github/actions/rust-toolchain replaced that one).', file=sys.stderr)
    sys.exit(1)

print(f'audit-action-pins: OK — {external} external uses: in {len(seen)} file(s), every one pinned by SHA or digest.')
PY
