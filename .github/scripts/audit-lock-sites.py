#!/usr/bin/env python3
"""audit-lock-sites — every lock site is registered, or is in a baseline that only shrinks.

Run through .github/scripts/audit-lock-sites.sh; that file's header states the rule, what counts as
a site, and what this scanner does not see. This file is the scanner and the comparator.

Bash cannot parse dollar-quoted plpgsql bodies or Rust raw strings, and those are exactly where the
locks live, so this half is Python (stdlib only: tomllib needs 3.11).
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
import tomllib
from collections import Counter
from pathlib import Path

REGISTER_REL = ".github/scripts/lock-register.toml"
REQUIRED_COLUMNS = ("key", "mode", "serializes", "rank", "alternative")

# Longest alternative first at each position, so "FOR NO KEY UPDATE" never also reads as "FOR UPDATE"
# and "FOR KEY SHARE" never as "FOR SHARE". Case-insensitive: SQL keywords are.
# The LOCK statement: LOCK [TABLE] [ONLY] name [*] [, ...] [IN mode MODE] [NOWAIT]. After LOCK comes
# TABLE, ONLY, a quoted name, a format() placeholder, or a bare name that the statement's grammar
# ends (a comma, ';', '*', IN, NOWAIT, the closing quote of an EXECUTE string, or the string's end).
LOCK_RE = re.compile(
    r"(?i)"
    r"\b(?P<adv>pg_(?:try_)?advisory_(?:xact_)?lock(?:_shared)?)\s*\("
    r"|\bFOR\s+(?P<row>NO\s+KEY\s+UPDATE|KEY\s+SHARE|UPDATE|SHARE)\b"
    r"|\b(?P<tbl>LOCK)\s+(?=TABLE\b|ONLY\b|\"|%|[A-Za-z_][A-Za-z0-9_.]*\s*(?:[,;*']|\bIN\b|\bNOWAIT\b|$))"
)
IDENT_OR_QUOTED = r'(?:"[^"]+"|%[A-Za-z]|[A-Za-z_][A-Za-z0-9_.$]*)'
LOCK_TARGET_RE = re.compile(
    rf"(?is)\s*(?:TABLE\s+)?(?:ONLY\s+)?(?P<names>{IDENT_OR_QUOTED}\s*\*?(?:\s*,\s*(?:ONLY\s+)?{IDENT_OR_QUOTED}\s*\*?)*)"
    r"(?:\s*\bIN\s+(?P<mode>[A-Za-z ]+?)\s+MODE\b)?"
)
# The statement a row lock closes: tokens read forward from the last ';' before the lock word.
STMT_TOKEN_RE = re.compile(
    rf"(?i)[()]|\b(?:SELECT|PERFORM)\b|\bFROM\s+(?:ONLY\s+)?(?P<rel>{IDENT_OR_QUOTED})?"
)


def norm_rel(raw: str) -> str:
    if raw.startswith("%"):
        return raw  # a format() placeholder: %I and %s differ
    name = raw.replace('"', "").lower()
    return name[len("public.") :] if name.startswith("public.") else name


def relation_of(text: str, pos: int) -> str:
    """The relation a row lock at pos locks: the first FROM of the SELECT (or PERFORM) that the lock
    clause closes, read at the lock's own parenthesis depth, so a subquery's FROM is not taken.
    A join's other tables and a 'FOR UPDATE OF alias' narrowing are not part of the name."""
    start = text.rfind(";", 0, pos) + 1
    depth, first_from = 0, {}
    for t in STMT_TOKEN_RE.finditer(text, start, pos):
        tok = t.group(0)
        if tok == "(":
            depth += 1
            first_from.pop(depth, None)
        elif tok == ")":
            first_from.pop(depth, None)
            depth = max(0, depth - 1)
        elif tok[:4].upper() == "FROM":
            if first_from.get(depth) == "":
                first_from[depth] = norm_rel(t.group("rel")) if t.group("rel") else "(subquery)"
        else:  # SELECT or PERFORM opens a statement at this depth
            first_from[depth] = ""
    return first_from.get(depth) or "?"


def advisory_key_of(raw: str, open_paren_end: int) -> str:
    """The advisory key, summarized as the functions it calls and the string literals it names
    ("hashtextextended 'gating_team:'"), so a variable's name is not part of the site's name."""
    close = paren_span(raw, open_paren_end - 1)
    arg = raw[open_paren_end : close - 1]
    parts = re.findall(r"[A-Za-z_][A-Za-z0-9_.]*(?=\s*\()|'(?:[^']|'')*'", arg)
    if parts:
        return " ".join(parts)
    return " ".join(arg.split())[:60] or "?"


def label_of(m: re.Match[str], text: str, raw: str) -> str:
    """The lock and what it locks, for a site's name: "FOR UPDATE on kb_resources",
    "pg_advisory_xact_lock on hashtextextended 'jobs'", "LOCK TABLE kb_events IN SHARE MODE".
    text is the scanned text (literals may be blanked); raw is the same text, offsets kept, with
    its string literals intact, for an advisory key."""
    if m.group("adv"):
        return f"{m.group('adv').lower()} on {advisory_key_of(raw, m.end())}"
    if m.group("row"):
        return f"FOR {' '.join(m.group('row').upper().split())} on {relation_of(text, m.start())}"
    t = LOCK_TARGET_RE.match(raw, m.end())
    names = (
        ", ".join(
            norm_rel(n.strip().rstrip("*").strip())
            for n in re.split(r"\s*,\s*", re.sub(r"(?i)\bONLY\s+", "", t.group("names")))
        )
        if t
        else "?"
    )
    mode = (
        " ".join(t.group("mode").upper().split()) if t and t.group("mode") else "ACCESS EXCLUSIVE"
    )
    return f"LOCK TABLE {names} IN {mode} MODE"


def blank(s: str) -> str:
    """Same length, newlines kept, so offsets and line numbers survive stripping."""
    return re.sub(r"[^\n]", " ", s)


# ---------------------------------------------------------------------------------------------- SQL


def strip_sql_comments(text: str) -> str:
    """Blank '--' and '/* */' comments, keeping every offset. Single-quoted strings are kept (dynamic
    SQL in an EXECUTE string is still read) and skipped over, so a '--' inside one is no comment.
    A dollar-quoted literal is lexed the same way inside its own tags: a function body's comments
    are blanked, and an apostrophe in a dollar-quoted COMMENT's prose cannot open a string that
    runs past its closing tag."""
    out, i, n = [], 0, len(text)
    while i < n:
        if text.startswith("--", i):
            j = text.find("\n", i)
            j = n if j < 0 else j
            out.append(blank(text[i:j]))
            i = j
        elif text.startswith("/*", i):
            j = text.find("*/", i + 2)
            j = n if j < 0 else j + 2
            out.append(blank(text[i:j]))
            i = j
        elif text[i] == "'":
            j = i + 1
            while j < n:
                if text[j] == "'":
                    if j + 1 < n and text[j + 1] == "'":
                        j += 2
                        continue
                    break
                j += 1
            out.append(text[i : j + 1])
            i = j + 1
        elif (
            text[i] == "$"
            and (tag := TAG_RE.match(text, i))
            and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_"))
        ):
            j = text.find(tag.group(0), tag.end())
            j = n if j < 0 else j
            out.append(
                tag.group(0)
                + strip_sql_comments(text[tag.end() : j])
                + text[j : j + len(tag.group(0))]
            )
            i = j + len(tag.group(0))
        else:
            out.append(text[i])
            i += 1
    return prose_blanked("".join(out))


# A lock word inside these string literals is prose, not SQL: a COMMENT ON's text, and a RAISE's
# message. Every other single-quoted string is kept, because EXECUTE runs one.
# CREATE POLICY's 'FOR UPDATE' names the command a row-level-security policy applies to, not a lock.
PROSE_RE = re.compile(
    r"(?is)\bCOMMENT\s+ON\b[^;']*?\bIS\s+E?'(?:[^']|'')*'"
    r"|\bRAISE\s+(?:EXCEPTION|WARNING|NOTICE|INFO|LOG|DEBUG)?\s*'(?:[^']|'')*'"
    r"|\bCREATE\s+POLICY\b[^;]*?\bFOR\s+(?:ALL|SELECT|INSERT|UPDATE|DELETE)\b"
)


def prose_blanked(text: str) -> str:
    return PROSE_RE.sub(lambda m: blank(m.group(0)), text)


CREATE_FN_RE = re.compile(
    r'(?i)\bCREATE\s+(?:OR\s+REPLACE\s+)?(?:FUNCTION|PROCEDURE)\s+(?P<name>[A-Za-z0-9_."]+)\s*\('
)
DROP_FN_RE = re.compile(
    r"(?i)\bDROP\s+(?:FUNCTION|PROCEDURE)\s+(?:IF\s+EXISTS\s+)?(?P<list>[^;]+);"
)
DO_RE = re.compile(r"(?i)\bDO\s+(?P<tag>\$[A-Za-z0-9_]*\$)")
TAG_RE = re.compile(r"\$[A-Za-z0-9_]*\$")


def norm_fn_name(raw: str) -> str:
    name = raw.replace('"', "").lower()
    return name[len("public.") :] if name.startswith("public.") else name


def paren_span(text: str, open_at: int) -> int:
    """Index just past the ')' matching the '(' at open_at."""
    depth = 0
    for k in range(open_at, len(text)):
        if text[k] == "(":
            depth += 1
        elif text[k] == ")":
            depth -= 1
            if depth == 0:
                return k + 1
    return len(text)


def arity(params: str) -> int:
    """Top-level comma count of a parameter list's inside; '' is 0. OUT parameters count: an
    overload is told apart by name and arity, which is close enough to tell this repo's apart."""
    inner = params.strip()
    if not inner:
        return 0
    depth, commas = 0, 0
    for ch in inner:
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        elif ch == "," and depth == 0:
            commas += 1
    return commas + 1


def split_top(s: str) -> list[str]:
    parts, depth, cur = [], 0, []
    for ch in s:
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        if ch == "," and depth == 0:
            parts.append("".join(cur))
            cur = []
        else:
            cur.append(ch)
    parts.append("".join(cur))
    return parts


def sql_bodies(text: str):
    """Yield (kind, name, start, end) for each CREATE FUNCTION/PROCEDURE and DO block: the span
    from the keyword through the body's closing dollar-quote tag."""
    for m in CREATE_FN_RE.finditer(text):
        close = paren_span(text, m.end() - 1)
        name = f"{norm_fn_name(m.group('name'))}/{arity(text[m.end() : close - 1])}"
        # The body opens before the header's first ';' (RETURNS, LANGUAGE, SET and AS hold none). A
        # dollar tag past it belongs to a later statement, never to this function.
        semi = text.find(";", close)
        semi = len(text) if semi < 0 else semi
        tag = TAG_RE.search(text, close, semi)
        if tag:
            end = text.find(tag.group(0), tag.end())
            end = len(text) if end < 0 else end + len(tag.group(0))
            yield ("function", name, m.start(), end)
            continue
        quoted = re.compile(r"(?i)\bAS\s+'(?:[^']|'')*'").search(text, close)
        if quoted and quoted.start() < semi:
            yield ("function", name, m.start(), quoted.end())
    for m in DO_RE.finditer(text):
        end = text.find(m.group("tag"), m.end())
        end = len(text) if end < 0 else end + len(m.group("tag"))
        yield ("do", "DO block", m.start(), end)


def blank_strings(text: str, dollar: bool = True) -> str:
    """Blank every single-quoted and dollar-quoted literal's content. Applied to a migration's
    top level only (function bodies already blanked out of it): outside a function nothing
    EXECUTEs a string, so a lock word in one is prose: a COMMENT ON, a migration's declaration."""
    out, i, n = [], 0, len(text)
    while i < n:
        if text[i] == "'":
            j = i + 1
            while j < n:
                if text[j] == "'":
                    if j + 1 < n and text[j + 1] == "'":
                        j += 2
                        continue
                    break
                j += 1
            out.append("'" + blank(text[i + 1 : j]) + "'")
            i = j + 1
            continue
        tag = TAG_RE.match(text, i) if dollar else None
        if tag:
            j = text.find(tag.group(0), tag.end())
            j = n if j < 0 else j
            out.append(tag.group(0) + blank(text[tag.end() : j]) + tag.group(0))
            i = j + len(tag.group(0))
            continue
        out.append(text[i])
        i += 1
    return "".join(out)


def scan_migrations(root: Path):
    """Sites in migrations/*.sql, in apply (file-name) order.

    A function's sites belong to its LIVE definition: the last CREATE of that name and arity, unless
    a later DROP removed it. A redefinition replaces the earlier body, so the earlier body's locks
    no longer run and are not sites. A site in a live function is named by the function, not the
    migration, so it keeps its name when a later migration redefines the function around it.
    A lock outside any function (a DO block, a top-level statement) ran once, when its migration
    applied, and is named by the migration."""
    mig_dir = root / "migrations"
    files = sorted(p for p in mig_dir.glob("*.sql") if p.is_file()) if mig_dir.is_dir() else []
    live: dict[str, list[str]] = {}  # fn/arity -> modes in its live body
    live_where: dict[str, str] = {}
    oneshot: Counter[str] = Counter()
    for path in files:
        rel = path.relative_to(root).as_posix()
        text = strip_sql_comments(path.read_text(encoding="utf-8", errors="replace"))
        bodies = sorted(sql_bodies(text), key=lambda b: b[2])
        events = []  # (offset, kind, payload)
        for m in DROP_FN_RE.finditer(text):
            for item in split_top(m.group("list")):
                item = item.strip()
                nm = re.match(r'([A-Za-z0-9_."]+)\s*(\(.*\))?', item, re.S)
                if not nm:
                    continue
                name = norm_fn_name(nm.group(1))
                if nm.group(2) is None:
                    events.append((m.start(), "drop-all", name))
                else:
                    events.append((m.start(), "drop", f"{name}/{arity(nm.group(2)[1:-1])}"))
        for kind, name, start, end in bodies:
            modes = [label_of(lm, text, text) for lm in LOCK_RE.finditer(text, start, end)]
            if kind == "function":
                events.append((start, "create", (name, modes)))
            elif modes:
                for md in modes:
                    oneshot[f"{rel} :: DO block :: {md}"] += 1
        top = list(text)
        for _, _, s, e in bodies:
            top[s:e] = blank(text[s:e])
        top_raw = "".join(top)
        top_text = blank_strings(top_raw)
        for lm in LOCK_RE.finditer(top_text):
            oneshot[f"{rel} :: top level :: {label_of(lm, top_text, top_raw)}"] += 1
        for _, kind, payload in sorted(events, key=lambda e: e[0]):
            if kind == "create":
                name, modes = payload
                live[name] = modes
                live_where[name] = rel
            elif kind == "drop":
                live.pop(payload, None)
            else:
                for k in [k for k in live if k.split("/")[0] == payload]:
                    live.pop(k)
    sites: Counter[str] = Counter(oneshot)
    where: dict[str, str] = {}
    for name, modes in live.items():
        for md in modes:
            key = f"sql function {name} :: {md}"
            sites[key] += 1
            where[key] = live_where[name]
    return sites, where, len(files)


# --------------------------------------------------------------------------------------------- Rust

RAW_OPEN_RE = re.compile(r'b?r(#*)"')
CHAR_RE = re.compile(r"'(?:\\u\{[0-9A-Fa-f]{1,6}\}|\\x[0-9A-Fa-f]{2}|\\.|[^\\'\n])'")
# A backslash-newline in a non-raw string continues it, eating the next line's indentation.
ESCAPE_RE = re.compile(r"\\(.)")
CONTINUATION_RE = re.compile(r"\\\r?\n[ \t]*")
IDENT = r"[A-Za-z_][A-Za-z0-9_]*"


def rust_tokens(text: str):
    """Split Rust source into ('code', s, off), ('str', s, off) and ('raw', s, off) pieces (a raw
    string is r"..." or r#"..."#); comments and char literals are dropped.
    Handles // and nested /* */ comments, "..." with escapes, r#"..."# raw strings, and char
    literals well enough not to mistake '"' for a string start."""
    i, n = 0, len(text)
    code_start = 0
    while i < n:
        c = text[i]
        if text.startswith("//", i):
            if code_start < i:
                yield ("code", text[code_start:i], code_start)
            j = text.find("\n", i)
            i = n if j < 0 else j
            code_start = i
        elif text.startswith("/*", i):
            if code_start < i:
                yield ("code", text[code_start:i], code_start)
            depth, j = 1, i + 2
            while j < n and depth:
                if text.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif text.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            i = code_start = j
        elif (
            (c == "r" or c == "b")
            and (m := RAW_OPEN_RE.match(text, i))
            and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_"))
        ):
            if code_start < i:
                yield ("code", text[code_start:i], code_start)
            close = '"' + m.group(1)
            j = text.find(close, m.end())
            j = n if j < 0 else j
            yield ("raw", text[m.end() : j], m.end())
            i = code_start = j + len(close)
        elif c == '"':
            if code_start < i:
                yield ("code", text[code_start:i], code_start)
            j = i + 1
            while j < n and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            yield ("str", text[i + 1 : j], i + 1)
            i = code_start = j + 1
        elif c == "'" and (cm := CHAR_RE.match(text, i)):
            # A char literal leaves the code token, so a '{' or '}' in one is never a brace.
            if code_start < i:
                yield ("code", text[code_start:i], code_start)
            i = code_start = cm.end()
        else:
            i += 1
    if code_start < n:
        yield ("code", text[code_start:], code_start)


def impl_name(header: str) -> str:
    """'impl<T> Trait for Foo<T> where ...' -> 'Foo'."""
    h = re.sub(r"\bwhere\b.*", "", header, flags=re.S)
    h = re.sub(r"^impl\s*", "", h.strip())
    depth, out = 0, []
    for ch in h:  # drop generic arguments
        if ch == "<":
            depth += 1
        elif ch == ">":
            depth -= 1
        elif depth == 0:
            out.append(ch)
    h = "".join(out)
    if re.search(r"\bfor\b", h):
        h = re.split(r"\bfor\b", h)[-1]
    idents = re.findall(IDENT, h)
    return idents[-1] if idents else "impl"


# Item-position keywords only: 'impl' and 'const'/'static' open a line (an argument's 'impl Trait'
# or a "'static" bound is not an item), and 'fn' is followed by a name (a 'fn(u32)' type is not).
VIS = r"(?:pub(?:\([^)]*\))?\s+)?"
SCOPE_RE = re.compile(
    rf"(?m)\bfn\s+(?P<fn>{IDENT})"
    rf"|^\s*{VIS}mod\s+(?P<mod>{IDENT})\s*\{{"
    rf"|^\s*(?:unsafe\s+)?(?P<impl>impl)\b"
    rf"|^\s*{VIS}(?:const|static)\s+(?P<item>{IDENT})\s*:"
)
TEST_MODS = ("mod tests", "mod test")
# A Rust string is read as SQL when it holds one of these, or when its lock word is upper case (this
# repo writes SQL keywords in upper case, so an upper-case fragment such as " FOR UPDATE" counts).
# LOCK is not one: "could not lock the team" is prose, and a lower-case "lock x in" reads as a
# LOCK statement. A lower-case LOCK statement in Rust counts only beside one of these verbs.
SQL_VERB_RE = re.compile(r"(?i)\b(?:SELECT|PERFORM|UPDATE|DELETE|INSERT|WITH)\b")


def scan_rust_file(path: Path, rel: str, sites: Counter[str]) -> None:
    text = path.read_text(encoding="utf-8", errors="replace")
    stack: list[str | None] = []  # one frame per open '{': a scope name, or None
    pending: str | None = None  # a fn/mod/impl name waiting for its '{'
    pending_impl_from: int | None = None
    item: str | None = None  # the last const/static, for a string outside any fn
    for kind, s, off in rust_tokens(text):
        if kind in ("str", "raw"):
            if any(f in TEST_MODS for f in stack):
                continue
            if kind == "str":
                s = CONTINUATION_RE.sub("", s)
                # \n, \r and \t are whitespace to SQL; an escape is read as one unit, so \\n
                # (a backslash, then n) stays as it is.
                s = ESCAPE_RE.sub(lambda e: " " if e.group(1) in "nrt" else e.group(0), s)
            # SQL embedded in Rust is plain SQL, never a function body, so a single-quoted literal
            # in it is data (a pg_stat_activity ILIKE pattern), never EXECUTEd: blank it. A dollar-
            # quoted DO block stays readable.
            raw_sql = strip_sql_comments(s)
            body = blank_strings(raw_sql, dollar=False)
            looks_sql = SQL_VERB_RE.search(body) is not None
            frames = [f for f in stack if f]
            in_fn = any(not f.startswith(("mod ", "impl ")) for f in frames)
            names = [f.split(" ", 1)[1] if f.startswith(("mod ", "impl ")) else f for f in frames]
            if not in_fn and item:
                names.append(item)
            scope = "::".join(names) or "<module>"
            for lm in LOCK_RE.finditer(body):
                if not looks_sql and lm.group(0) != lm.group(0).upper():
                    continue  # a lower-case lock word in a string with no SQL verb is prose
                sites[f"{rel} :: {scope} :: {label_of(lm, body, raw_sql)}"] += 1
            continue
        k = 0
        while k < len(s):
            m = SCOPE_RE.search(s, k)
            nxt = min(
                [p for p in (s.find("{", k), s.find("}", k), s.find(";", k)) if p >= 0],
                default=-1,
            )
            if m and (nxt < 0 or m.start() < nxt):
                if m.group("fn"):
                    pending = m.group("fn")
                elif m.group("mod"):
                    pending = "mod " + m.group("mod")
                elif m.group("impl"):
                    pending, pending_impl_from = None, off + m.start()
                elif m.group("item"):
                    item = m.group("item")
                k = m.end() - (1 if m.group("mod") else 0)
                continue
            if nxt < 0:
                break
            ch = s[nxt]
            if ch == "{":
                if pending_impl_from is not None and pending is None:
                    stack.append("impl " + impl_name(text[pending_impl_from : off + nxt]))
                    pending_impl_from = None
                else:
                    stack.append(pending)
                pending = None
            elif ch == "}":
                if stack:
                    stack.pop()
                if not stack:
                    item = None
            else:  # ';' ends a bodiless fn declaration
                pending = None
                pending_impl_from = None
            k = nxt + 1


def is_test_file(rel_to_src: str) -> bool:
    """A sibling test-module file (R24 puts DB test modules there): tests.rs, *_tests.rs,
    *_test.rs, or anything under a tests/ directory inside src/."""
    parts = rel_to_src.split("/")
    name = parts[-1]
    return name == "tests.rs" or name.endswith(("_tests.rs", "_test.rs")) or "tests" in parts[:-1]


def scan_rust(root: Path) -> tuple[Counter[str], int]:
    """Sites in SQL embedded in shipped Rust: every string literal in crates/*/src/**/*.rs, except
    test-module files and inline 'mod tests' / 'mod test' blocks. crates/*/tests, benches and
    examples are not read."""
    sites: Counter[str] = Counter()
    crates = root / "crates"
    files = sorted(
        p
        for p in (crates.glob("*/src/**/*.rs") if crates.is_dir() else [])
        if not is_test_file("/".join(p.relative_to(crates).parts[2:]))
    )
    for path in files:
        scan_rust_file(path, path.relative_to(root).as_posix(), sites)
    return sites, len(files)


# ----------------------------------------------------------------------------------------- register


def toml_key(site: str) -> str:
    """A site name as a TOML basic-string key: backslash and quote escaped, so a key such as
    concat_ws '\\x1f' reads back as the same text under any TOML version."""
    return '"' + site.replace("\\", "\\\\").replace('"', '\\"') + '"'


def load_register(text: str, label: str) -> tuple[dict[str, int], dict[str, dict], list[str]]:
    errs: list[str] = []
    try:
        data = tomllib.loads(text)
    except tomllib.TOMLDecodeError as e:
        return {}, {}, [f"{label}: not valid TOML: {e}"]
    baseline = data.get("baseline", {})
    for k, v in baseline.items():
        if not isinstance(v, int) or isinstance(v, bool) or v < 1:
            errs.append(f"{label}: baseline entry {k!r} must be a positive integer count")
    registered: dict[str, dict] = {}
    for entry in data.get("site", []):
        site = entry.get("site")
        if not isinstance(site, str) or not site:
            errs.append(f"{label}: a [[site]] entry has no 'site'")
            continue
        if site in registered:
            errs.append(f"{label}: {site!r} is registered twice")
        registered[site] = entry
    return baseline, registered, errs


def resolve_base_register(repo: Path) -> tuple[str | None, str]:
    """The register as the base revision holds it. Returns (text or None, note)."""
    override = os.environ.get("LOCK_REGISTER_BASE_FILE")
    if override is not None:
        if override == "none":
            return None, "no base register (test seam)"
        return Path(override).read_text(
            encoding="utf-8"
        ), "base register from LOCK_REGISTER_BASE_FILE"
    in_ci = bool(os.environ.get("GITHUB_ACTIONS"))
    args = [a for a in sys.argv[1:] if a != "--list"]
    base = (args[0] if args else "") or os.environ.get("GITHUB_BASE_SHA", "")
    if not base:
        if in_ci:
            return (
                None,
                "no base revision (a push, not a PR or queue run): baseline growth not compared",
            )
        base = "origin/main"
    ok = subprocess.run(
        ["git", "-C", str(repo), "rev-parse", "--verify", "--quiet", f"{base}^{{tree}}"],
        capture_output=True,
    )
    if ok.returncode != 0:
        if in_ci:
            print(
                f"audit-lock-sites: FAIL: cannot resolve the base revision {base!r}.",
                file=sys.stderr,
            )
            print("  The workflow must fetch it before this step.", file=sys.stderr)
            sys.exit(2)
        return (
            None,
            f"WARNING: cannot resolve {base!r}; baseline growth NOT compared (CI compares it)",
        )
    # Whether the register exists at the base is read from the tree, which a blobless clone holds
    # locally. Only a path the tree lacks means "this change seeds it"; a path it holds whose
    # content cannot be read is a failure to look, never a clean pass.
    listed = subprocess.run(
        ["git", "-C", str(repo), "ls-tree", "--name-only", base, "--", REGISTER_REL],
        capture_output=True,
        text=True,
    )
    if listed.returncode != 0:
        return cannot_look(in_ci, f"cannot list {REGISTER_REL} in {base!r}'s tree")
    if not listed.stdout.strip():
        return None, f"the register does not exist at {base}: this change seeds it"
    shown = subprocess.run(
        ["git", "-C", str(repo), "show", f"{base}:{REGISTER_REL}"], capture_output=True, text=True
    )
    if shown.returncode != 0:
        return cannot_look(
            in_ci, f"{REGISTER_REL} exists at {base!r} but its content could not be read"
        )
    return shown.stdout, f"baseline compared against {base}"


def cannot_look(in_ci: bool, why: str) -> tuple[None, str]:
    if in_ci:
        print(f"audit-lock-sites: FAIL: {why}.", file=sys.stderr)
        print(
            "  The baseline cannot be compared against the base, so this run cannot pass.",
            file=sys.stderr,
        )
        sys.exit(2)
    return None, f"WARNING: {why}; baseline growth NOT compared (CI compares it)"


def main() -> int:
    repo = Path(
        subprocess.run(
            ["git", "rev-parse", "--show-toplevel"], capture_output=True, text=True, check=True
        ).stdout.strip()
    )
    root = Path(os.environ.get("LOCK_SITES_SCAN_ROOT") or repo)
    reg_path = Path(os.environ.get("LOCK_REGISTER_FILE") or (repo / REGISTER_REL))

    sql_sites, sql_where, n_mig = scan_migrations(root)
    rust_sites, n_rs = scan_rust(root)
    if n_mig == 0 or n_rs == 0:
        print(
            f"audit-lock-sites: FAIL: read {n_mig} migration(s) and {n_rs} Rust file(s) under {root};"
            " a scan that reads nothing has lost its target.",
            file=sys.stderr,
        )
        return 1
    current: Counter[str] = sql_sites + rust_sites

    if os.environ.get("UPDATE_BASELINE") or "--list" in sys.argv[1:]:
        for k in sorted(current):
            print(f"{toml_key(k)} = {current[k]}")
        return 0

    if not reg_path.is_file():
        print(f"audit-lock-sites: FAIL: no register at {reg_path}", file=sys.stderr)
        return 1
    baseline, registered, errs = load_register(reg_path.read_text(encoding="utf-8"), reg_path.name)
    fail = bool(errs)
    for e in errs:
        print(f"audit-lock-sites: {e}", file=sys.stderr)

    def where(site: str) -> str:
        return f" (live definition in {sql_where[site]})" if site in sql_where else ""

    for site, entry in sorted(registered.items()):
        missing = [
            c
            for c in REQUIRED_COLUMNS
            if entry.get(c) is None or (isinstance(entry[c], str) and not entry[c].strip())
        ]
        if missing:
            print(
                f"audit-lock-sites: registered site {site!r} lacks {', '.join(missing)}."
                " A registered entry carries every column; a site without them stays in the baseline.",
                file=sys.stderr,
            )
            fail = True
        if "rank" in entry and not (
            isinstance(entry["rank"], int) and not isinstance(entry["rank"], bool)
        ):
            print(
                f"audit-lock-sites: registered site {site!r}: rank must be an integer.",
                file=sys.stderr,
            )
            fail = True
        count = entry.get("count", 1)
        if not isinstance(count, int) or isinstance(count, bool) or count < 1:
            print(
                f"audit-lock-sites: registered site {site!r}: count must be a positive integer.",
                file=sys.stderr,
            )
            fail = True
        if site in baseline:
            print(
                f"audit-lock-sites: {site!r} is both registered and in the baseline; delete its baseline line.",
                file=sys.stderr,
            )
            fail = True

    for site in sorted(current):
        n = current[site]
        if site in registered:
            want = registered[site].get("count", 1)
            if n > want:
                print(
                    f"audit-lock-sites: {site} takes {n} lock(s); its register entry covers {want}{where(site)}."
                    " Register the new one: raise 'count' and say in its columns what it serializes.",
                    file=sys.stderr,
                )
                fail = True
            elif n < want:
                print(
                    f"audit-lock-sites: {site} now takes {n} lock(s); its register entry says {want}. Lower 'count'.",
                    file=sys.stderr,
                )
                fail = True
        elif site in baseline:
            if n > baseline[site]:
                print(
                    f"audit-lock-sites: {site} takes {n} lock(s); the baseline holds {baseline[site]}{where(site)}."
                    " A new lock site is registered with full columns, never added to the baseline.",
                    file=sys.stderr,
                )
                fail = True
            elif n < baseline[site]:
                print(
                    f"audit-lock-sites: {site} now takes {n} lock(s); lower its baseline count from {baseline[site]} to {n}.",
                    file=sys.stderr,
                )
                fail = True
        else:
            print(
                f"audit-lock-sites: {site} is a lock site the register does not hold{where(site)}."
                f" Add a [[site]] entry to {REGISTER_REL} with key, mode, serializes, rank and alternative.",
                file=sys.stderr,
            )
            fail = True

    for site in sorted(set(baseline) - set(current)):
        print(
            f"audit-lock-sites: baseline entry {site!r} matches no lock site now (removed, renamed or moved); delete its line.",
            file=sys.stderr,
        )
        fail = True
    for site in sorted(set(registered) - set(current)):
        print(
            f"audit-lock-sites: registered site {site!r} matches no lock site now; delete its entry or rename it to where the lock went.",
            file=sys.stderr,
        )
        fail = True

    base_text, note = resolve_base_register(repo)
    if base_text is not None:
        base_baseline, base_registered, base_errs = load_register(base_text, "base register")
        if base_errs:
            for e in base_errs:
                print(f"audit-lock-sites: {e}", file=sys.stderr)
            fail = True
        for site, n in sorted(baseline.items()):
            if site not in base_baseline:
                print(
                    f"audit-lock-sites: baseline entry {site!r} is new on this change. The baseline only shrinks:"
                    " register the site with full columns instead.",
                    file=sys.stderr,
                )
                fail = True
            elif n > base_baseline[site]:
                print(
                    f"audit-lock-sites: baseline entry {site!r} rose from {base_baseline[site]} to {n}. The baseline only shrinks:"
                    " register the new lock with full columns instead.",
                    file=sys.stderr,
                )
                fail = True

        for site, entry in sorted(registered.items()):
            before = base_registered.get(site)
            if before is None or entry.get("count", 1) <= before.get("count", 1):
                continue
            if all(entry.get(c) == before.get(c) for c in REQUIRED_COLUMNS):
                print(
                    f"audit-lock-sites: registered site {site!r} rose from {before.get('count', 1)}"
                    f" to {entry.get('count', 1)} lock(s) with its columns unchanged. Say in them what"
                    " the new lock serializes and where it ranks.",
                    file=sys.stderr,
                )
                fail = True

    if fail:
        return 1
    nb, nr = sum(baseline.values()), sum(e.get("count", 1) for e in registered.values())
    print(
        f"audit-lock-sites: {sum(current.values())} lock site(s) in {len(current)} scope(s):"
        f" {nr} registered, {nb} in the baseline ({len(baseline)} entries). {note}."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
