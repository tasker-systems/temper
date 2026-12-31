#!/bin/sh
# Vercel Ignored Build Step — decides whether this deployment builds.
#
# POLARITY IS INVERTED AND LOAD-BEARING: exit 0 SKIPS the build, exit 1 BUILDS it.
#
# Usage (from a project's vercel.json `ignoreCommand`):
#   sh "$(git rev-parse --show-toplevel)/scripts/vercel-ignore-build.sh" <project>
#
# where <project> is one of: temper-cloud, temper-ui, steward-agent, temper-mention.
#
# WHY THE INVOCATION GOES THROUGH `git rev-parse --show-toplevel`
#   Vercel runs the ignoreCommand from the project's **Root Directory**, which is a
#   dashboard setting this file cannot read and which differs per project — temper-cloud
#   builds from the repo root, the other three from their own package tree. A relative
#   path would therefore be correct for exactly one of the four. Resolving the repo root
#   from git makes one spelling work everywhere.
#
#   It is also fail-safe in the right direction: with no git checkout the substitution is
#   empty, `sh` cannot find the script, and a non-zero exit BUILDS.
#
# ── WHAT THIS REPLACED, AND WHY ────────────────────────────────────────────────────────
#
# This script used to serve temper-cloud alone, and only on preview. Two gaps followed
# from that, both measured rather than argued:
#
#   1. THE OTHER THREE PROJECTS HAD NO IGNORE STEP AT ALL. temper-ui, steward-agent and
#      temper-mention built on every push to every branch. PR #761 was six commits, all of
#      them under packages/temper-cloud, and it produced six full READY temper-ui preview
#      builds (dpl_2rBw18QYJQeveA3tv2opDfmjjXFr and five siblings) plus the same again for
#      steward and mention — ~18 builds of projects the PR did not touch. temper-cloud,
#      the actual subject, correctly cancelled all six.
#
#   2. PRODUCTION WAS EXEMPT WHOLESALE. The old rule was "production is never skipped: a
#      cost optimisation must not be able to stop a deploy". Sound as far as it goes, but
#      it meant a changeset that cannot alter the deployed artifact still paid a full
#      build on all four projects. Measured: cc280f98 changed exactly one file,
#      `internal/registers/coverage.yaml`, and drove production deploys of all four
#      including a full Rust build (dpl_Becya1uvj8yojtuEkKSwKoZodcg3). Ten of the forty
#      non-merge commits before it were the same shape.
#
# The old rule's INTENT survives and is what the trigger sets below encode: a cost
# optimisation must not be able to stop a deploy that matters. The change is that
# "matters" is now answered by asking whether the changeset can reach THIS project's
# output, instead of by declining to ask.
#
# ── WHY SKIPPING A PRODUCTION DEPLOY IS SAFE ───────────────────────────────────────────
#
# A skipped deployment leaves the production alias pointing at the previous one. That is
# the correct outcome precisely when the changeset could not have changed this project's
# output — the artifact that would have been built is the one already serving.
#
# The interaction that needs stating rather than assuming: since 2026-07-31 temper-cloud's
# buildCommand APPLIES additive schema (scripts/vercel-build.sh), so skipping its
# production build also skips a migration apply. That is safe only because `^migrations/`
# is in temper-cloud's trigger set — a changeset carrying a migration always builds, so
# there is never a pending migration whose deploy was skipped. Remove that entry and this
# paragraph stops being true.
#
# ── THIS RUNS IN VERCEL'S BUILD CONTAINER, SPAWNED VIA `sh -c` — POSIX sh, not bash ─────
#
# WHY THE PREVIEW BASE IS THE MERGE BASE WITH main, AND NOT VERCEL_GIT_PREVIOUS_SHA
#   The obvious base is VERCEL_GIT_PREVIOUS_SHA, and for a PREVIEW it is wrong twice over.
#
#   It is "the SHA of the last SUCCESSFUL deployment for this project and branch", so on
#   a project whose previews have never built it is simply UNSET — the very condition
#   this script exists to fix is what withholds its own input. Measured, not reasoned:
#   the first deployment through this script logged `no VERCEL_GIT_PREVIOUS_SHA` and
#   built, and it only became set once that build succeeded.
#
#   Worse, where it IS set it answers the wrong question. It asks "did the last PUSH
#   change something", which flickers across pushes; the question that decides whether
#   this deployment is worth building is "does this PR carry such a change", which is
#   stable. A PR that adds a migration in its first commit and changes the Rust that
#   calls it in its second would skip exactly the push where the PAIRING changed — the
#   one failure the schema/binary design exists to catch.
#
# WHY PRODUCTION USES VERCEL_GIT_PREVIOUS_SHA ANYWAY
#   Both objections are preview-specific and neither survives the move to main. Production
#   has always built, so the variable is set; and on main "what changed since the last
#   thing we deployed" IS the question — there is no PR whose interior could be split
#   across pushes.
#
#   Its behaviour under a SKIP is the property that makes this safe to iterate. A skipped
#   deployment is CANCELED, not successful, so the base does not advance and the changeset
#   accumulates until something in it triggers a build. The answer is in fact correct
#   either way: if the base did advance to a skipped commit, the diff from there still
#   contains every impacting change, because a skipped changeset by definition held none.
#
# WHAT THE BUILD CONTAINER ACTUALLY PROVIDES (measured 2026-07-30, real preview build)
#   git binary present; .git present; the clone is SHALLOW (10 commits) and does NOT
#   carry an origin/main ref, so the base must be fetched before it can be resolved.
#   `git fetch --no-tags --depth origin main` succeeds — network and credentials are
#   both available — and the merge base then resolves.
#
# CHANGED_PATHS and VERCEL_IGNORE_PROJECT are injected by the guard test and are never set
# in a real build.
set -u

# The branch every PR is cut from and merged back into. Not derivable from the Vercel
# environment — no VERCEL_GIT_* variable carries the repo's default branch.
DEFAULT_BRANCH="main"

# How much history to fetch when resolving the merge base. A branch that diverged
# further back than this resolves no merge base and therefore builds, which is the safe
# direction: too much building, never too little.
FETCH_DEPTH=200

PROJECT="${1:-${VERCEL_IGNORE_PROJECT:-}}"

# ---------------------------------------------------------------------------------------
# Per-project trigger sets.
#
# Each is an ERE matched against the changed-path list. A project builds when the
# changeset touches something that can reach ITS output, and skips otherwise.
#
# TWO RULES GOVERN WHAT BELONGS IN A SET, and both have already been paid for elsewhere in
# this repo:
#
#   * A GATE MUST RUN ITS OWN GATE. Every set includes `scripts/vercel-*.sh`, this script
#     among them. A canary whose own change skipped its rehearsal would be the one file
#     exempt from the rule it enforces — and a disarmed gate passes silently, so the PR
#     that breaks it would be precisely the PR that never runs it.
#
#   * INERTNESS IS PROVEN, NOT ASSUMED FROM A DIRECTORY NAME. The `file:` dependency
#     edges below were read out of the package manifests, not remembered:
#       packages/temper-cloud         -> temper-telemetry-ts
#       packages/temper-ui            -> temper-telemetry-ts, temper-design
#       packages/agent-workflows/steward -> temper-telemetry-ts, temper-ts
#       packages/agent-workflows/mention -> temper-telemetry-ts, temper-ts
#     A change to a linked client therefore rebuilds its dependants, and each dependant's
#     own tree covers its `vercel.json` and its ts-rs GENERATED types, which land inside
#     that tree (packages/temper-ui/src/lib/types/generated/,
#     packages/agent-workflows/mention/agent/generated/) rather than beside the Rust that
#     produced them.
#
#     The LOCKFILES divide on the same evidence. bun's `workspaces` list at the repo root
#     holds exactly two entries — packages/temper-cloud and packages/temper-ui — so the
#     root `bun.lock` and `package.json` govern those two builds and appear in both sets.
#     steward and mention each carry their OWN package-lock.json inside their tree, so
#     their tree root already covers it and the shared lockfile does not reach them.
# ---------------------------------------------------------------------------------------
case "${PROJECT}" in
  temper-cloud)
    # The Rust API and its deployable surface. `api/` holds the entrypoints, `crates/` the
    # workspace they compile from, `.sqlx/` the offline query cache the build reads under
    # SQLX_OFFLINE=true, and `migrations/` the schema this project's build APPLIES. `policy/`
    # holds the erasure-policy manifest the compiled binaries embed via `include_str!`, so a
    # policy-only commit changes the deployed artifact and must not skip the deploy. The sign-in
    # functions in `api/` bundle `clients/temper-telemetry-ts/`.
    TRIGGERS='^crates/|^packages/temper-cloud/|^clients/temper-telemetry-ts/|^api/|^migrations/|^policy/|^\.sqlx/|^Cargo\.(toml|lock)$|^rust-toolchain(\.toml)?$|^(bun\.lock|package\.json)$|^vercel\.json$|^scripts/vercel-[a-z0-9-]*\.sh$'
    ;;
  temper-ui)
    TRIGGERS='^packages/temper-ui/|^packages/temper-design/|^clients/temper-telemetry-ts/|^(bun\.lock|package\.json)$|^scripts/vercel-[a-z0-9-]*\.sh$'
    ;;
  steward-agent)
    TRIGGERS='^packages/agent-workflows/steward/|^clients/temper-ts/|^clients/temper-telemetry-ts/|^scripts/vercel-[a-z0-9-]*\.sh$'
    ;;
  temper-mention)
    TRIGGERS='^packages/agent-workflows/mention/|^clients/temper-ts/|^clients/temper-telemetry-ts/|^scripts/vercel-[a-z0-9-]*\.sh$'
    ;;
  *)
    # An unnamed or unrecognised project is a MISCONFIGURATION, and the safe response to
    # one is to build. Skipping would mean a project silently stopped deploying because
    # somebody renamed it — the failure mode with no symptom until production is stale.
    echo "build: project '${PROJECT}' is not one this script knows — building rather than guessing"
    exit 1
    ;;
esac

# FAIL CLOSED on an empty trigger set. `grep -qE ''` matches EVERY line, so an emptied
# TRIGGERS would make every changeset look impacting — which merely over-builds — but the
# reverse spelling of the same slip is what this guards: a set that silently matches
# nothing would skip every deploy forever. Checked rather than trusted, because it is one
# deleted string away and its symptom is a project that quietly stops shipping.
if [ -z "${TRIGGERS}" ]; then
  echo "FATAL: empty trigger set for '${PROJECT}' — refusing to decide." >&2
  exit 1
fi

# ---------------------------------------------------------------------------------------
# Validate the environment BEFORE the changeset, so the fail-safe is unconditional.
#
# This check used to live inside the derivation branch, which made it unreachable whenever
# a changeset was supplied directly. In a real build that is a distinction without a
# difference — CHANGED_PATHS is only ever set by the guard test — but "an unrecognised
# environment builds" is a safety guarantee, and a guarantee that holds only on the path
# somebody happened to exercise is not one.
# ---------------------------------------------------------------------------------------
if [ "${VERCEL_ENV:-}" != "production" ] && [ "${VERCEL_ENV:-}" != "preview" ]; then
  echo "build: VERCEL_ENV='${VERCEL_ENV:-}' not recognised — building rather than guessing"
  exit 1
fi

# ── NO PREVIEW FOR A DEPENDABOT BRANCH — a security rule, not a cost one ────────────────
#
# A Dependabot branch changes lockfiles to versions nobody here has reviewed yet, and a
# preview build installs them (install scripts included) with the project's Preview
# environment variables in reach. This step runs
# before the install, so skipping here means the new upstream code never runs on Vercel
# until a human has merged it. It covers security-update and version-update PRs alike.
# Previews only: production builds from main, which a Dependabot branch never is.
case "${VERCEL_ENV:-}:${VERCEL_GIT_COMMIT_REF:-}" in
  preview:dependabot/*)
    echo "skip: preview of Dependabot branch '${VERCEL_GIT_COMMIT_REF}' — unreviewed dependency code does not build here"
    exit 0
    ;;
  # ── NO PREVIEW FOR A MERGE-QUEUE BRANCH — a cost rule ─────────────────────────────────
  #
  # The merge queue pushes a `gh-readonly-queue/main/pr-<N>-<sha>` branch per queued PR to
  # re-run CI on the exact commit that will land. Nobody opens a preview of it: the PR
  # already had its own, and the commit becomes main within minutes, where production
  # decides for itself. Building it would pay every project's build a second time per PR,
  # and a Dependabot bump would install its versions here under a name the rule above
  # does not match. Previews only, like the rule above.
  preview:gh-readonly-queue/*)
    echo "skip: preview of merge-queue branch '${VERCEL_GIT_COMMIT_REF}' — CI tests it; the PR had its own preview"
    exit 0
    ;;
esac

# ---------------------------------------------------------------------------------------
# Determine the changeset.
# ---------------------------------------------------------------------------------------

# `+x` rather than `-n`, deliberately: CHANGED_PATHS set-but-empty means "the changeset
# is empty", while CHANGED_PATHS absent means "we have no changeset signal". Those are
# different questions with different safe answers — skip the first, derive the second —
# and `-n` would collapse them into one, sending an empty changeset down the derivation
# path and building every time the test harness asserts a skip.
if [ -n "${CHANGED_PATHS+x}" ]; then
  changed="${CHANGED_PATHS}"
else
  if ! command -v git >/dev/null 2>&1 || [ ! -d .git ]; then
    # Root Directory may put us inside a package; the repo root is where .git lives.
    if command -v git >/dev/null 2>&1 && git rev-parse --show-toplevel >/dev/null 2>&1; then
      cd "$(git rev-parse --show-toplevel)" || {
        echo "build: cannot reach the repo root — cannot determine the changeset"
        exit 1
      }
    else
      echo "build: no git checkout in the build container — cannot determine the changeset"
      exit 1
    fi
  fi

  if [ "${VERCEL_ENV:-}" = "production" ]; then
    # See "WHY PRODUCTION USES VERCEL_GIT_PREVIOUS_SHA ANYWAY" above.
    if [ -n "${VERCEL_GIT_PREVIOUS_SHA:-}" ]; then
      base="${VERCEL_GIT_PREVIOUS_SHA}"
      # The shallow clone may not carry it. Deepen once; if it still will not resolve,
      # fall through to the parent commit rather than guessing.
      if ! git cat-file -e "${base}^{commit}" 2>/dev/null; then
        git fetch --no-tags --depth="${FETCH_DEPTH}" origin "${base}" >/dev/null 2>&1 || true
      fi
      if ! git cat-file -e "${base}^{commit}" 2>/dev/null; then
        echo "note: VERCEL_GIT_PREVIOUS_SHA ${base} is not reachable in this clone — using HEAD~1"
        base="HEAD~1"
      fi
    else
      echo "note: no VERCEL_GIT_PREVIOUS_SHA (first deploy through this gate) — using HEAD~1"
      base="HEAD~1"
    fi

    if ! git cat-file -e "${base}^{commit}" 2>/dev/null; then
      echo "build: no usable base on production — building rather than guessing"
      exit 1
    fi
  else
    # Preview — validated above, so this arm is reached only for VERCEL_ENV=preview.
    #
    # THE FETCH IS NOT RELIABLE, AND THE FIRST VERSION OF THIS HID THAT.
    #   `[observed — 2026-08-23, PR #765]` On the very first deployment through this gate,
    #   three projects ran it against the SAME commit of the SAME repo and disagreed:
    #   steward-agent resolved its changeset and named the two files that matched, while
    #   temper-ui and temper-mention both printed `could not fetch main` and fell through
    #   to building. Same clone line in all three logs, same branch, same SHA.
    #
    #   The failure direction was right — they built — but a gate that silently defaults to
    #   "build" on every push is not a gate, it is the unguarded behaviour with extra steps,
    #   which is precisely what this change exists to remove. And because the original
    #   spelling sent git's stderr to /dev/null, the log said only THAT it failed and never
    #   WHY. A skip is not a pass, and neither is a fail-safe: both have to say what they
    #   did and what they could not establish.
    #
    # So: keep git's error and print it, try more than one way to reach the base, and only
    # then fall back to building — loudly, with the reason attached.
    fetch_err=""
    base_ref=""

    # WHERE TO FETCH FROM, and why there is more than one candidate.
    #   `[observed — 2026-08-23, PR #765]` The reason temper-ui and temper-mention could not
    #   fetch is not a transient and not credentials:
    #
    #     fatal: 'origin' does not appear to be a git repository
    #
    #   Their build clones simply HAVE NO `origin` REMOTE. steward-agent's did, against the
    #   same repo and commit, which is why the three disagreed. Retrying a deterministic
    #   failure is pointless, so the second candidate is a different REMOTE rather than a
    #   second attempt at the same one: the repository's own HTTPS URL, rebuilt from the
    #   VERCEL_GIT_* variables. temper is a PUBLIC repo, so an unauthenticated fetch of it
    #   succeeds; on a private repo or a fork it will not, and the chain below continues.
    #
    # An explicit refspec, rather than the bare `origin main` form the first version used.
    # The bare form writes FETCH_HEAD only; naming the destination gives a stable ref that
    # survives a later fetch and can be tested for afterwards.
    remotes="origin"
    if [ -n "${VERCEL_GIT_REPO_OWNER:-}" ] && [ -n "${VERCEL_GIT_REPO_SLUG:-}" ]; then
      remotes="${remotes} https://github.com/${VERCEL_GIT_REPO_OWNER}/${VERCEL_GIT_REPO_SLUG}.git"
    fi

    for remote in ${remotes}; do
      if fetch_err="$(git fetch --no-tags --depth="${FETCH_DEPTH}" "${remote}" \
            "+refs/heads/${DEFAULT_BRANCH}:refs/remotes/origin/${DEFAULT_BRANCH}" 2>&1)"; then
        base_ref="refs/remotes/origin/${DEFAULT_BRANCH}"
        echo "note: fetched ${DEFAULT_BRANCH} from ${remote}"
        break
      fi
      echo "note: could not fetch ${DEFAULT_BRANCH} from ${remote}: ${fetch_err}"
    done

    # The clone may already carry the ref even when fetching it failed — Vercel's clone
    # configuration is not ours to rely on either way, so this is checked rather than
    # assumed in both directions.
    if [ -z "${base_ref}" ] && git rev-parse --verify -q "refs/remotes/origin/${DEFAULT_BRANCH}" >/dev/null 2>&1; then
      base_ref="refs/remotes/origin/${DEFAULT_BRANCH}"
      echo "note: fetch failed but origin/${DEFAULT_BRANCH} is already present — using it"
    fi

    # Last resort before giving up: the previous successful deployment of THIS project on
    # THIS branch. It is a worse base than the merge base (it answers "since the last push
    # that built" rather than "what this PR carries") but it is a real one, and a real base
    # beats defaulting to build on every push.
    if [ -z "${base_ref}" ] && [ -n "${VERCEL_GIT_PREVIOUS_SHA:-}" ] \
       && git cat-file -e "${VERCEL_GIT_PREVIOUS_SHA}^{commit}" 2>/dev/null; then
      base_ref="${VERCEL_GIT_PREVIOUS_SHA}"
      echo "note: falling back to VERCEL_GIT_PREVIOUS_SHA — a narrower changeset than the PR's"
    fi

    if [ -z "${base_ref}" ]; then
      echo "build: could not establish a base for ${DEFAULT_BRANCH} — cannot determine the changeset"
      echo "       last git error: ${fetch_err:-<none>}"
      echo "       THIS IS THE FAIL-SAFE, NOT A VERDICT: nothing about this changeset was"
      echo "       checked. If this line is routine rather than rare, the gate is inert."
      exit 1
    fi

    base="$(git merge-base "${base_ref}" HEAD 2>/dev/null || true)"
    if [ -z "${base}" ]; then
      # Measured, not assumed: a real preview build reports
      # `no merge base with main within 200 commits` even though the fetch succeeded.
      # Vercel's clone is SHALLOW, and a shallow boundary commit has no recorded parents,
      # so the branch's history and the fetched main are two disconnected islands — no
      # common ancestor is reachable and DEEPENING THE FETCH DOES NOT HELP.
      #
      # Comparing the two trees directly needs no ancestry, so it works regardless. It can
      # over-report — a change that landed on main but is not on this branch shows up as a
      # difference — and over-reporting BUILDS, which is the safe direction.
      base="${base_ref}"
      echo "note: no merge base (shallow clone) — comparing trees against ${DEFAULT_BRANCH} tip"
    fi
  fi

  changed="$(git diff --name-only "${base}" HEAD 2>/dev/null || echo "__UNKNOWN__")"
fi

if [ "${changed}" = "__UNKNOWN__" ]; then
  echo "build: could not diff the changeset"
  exit 1
fi

# ---------------------------------------------------------------------------------------
# Decide.
# ---------------------------------------------------------------------------------------
if printf '%s\n' "${changed}" | grep -qE "${TRIGGERS}"; then
  echo "build: ${PROJECT} — the changeset touches something this project is built from"
  printf '%s\n' "${changed}" | grep -E "${TRIGGERS}" | sed 's/^/  /'
  exit 1
fi

echo "skip: ${PROJECT} (${VERCEL_ENV:-unknown}) — nothing in this changeset reaches it"
exit 0
