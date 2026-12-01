#!/usr/bin/env python3
"""Keep the Session acceptance ledger honest about what was proven.

The ledger in ``docs/design/session-execution-test-acceptance/`` binds each
scenario to tests and execution receipts. A green ledger must not be produced
by a name, a zero-assertion binding, a skipped or compile-only run, a receipt
whose source identity was rewritten, or a suite total. This checker decides
those questions from the ledger and the source it cites; it does not run any
test and it is not a second runner.

The symbols-v1 catalog identifies functions, named JavaScript statements and
assertion syntax, never source line numbers. Identical assertions cited together
carry their explicit multiplicity; Python control context distinguishes copies
in different branches. Source relocation never rewrites execution receipts.
Legacy catalogs retain --fix compatibility, but cannot introduce line-based
locations into the migrated catalog.

Decision table (each rule refuses with its code; ``--self-test`` executes every
refusal against a mutated copy of a minimal ledger):

| Code | Cause                                                      | Effect  |
| ---- | ---------------------------------------------------------- | ------- |
| L01  | counts disagree with the cases they summarize              | refuse  |
| L02  | a binding, group entrypoint or cited source path is absent | refuse  |
| L03  | a clause binding names a function its file does not define | refuse  |
| L04  | a cited assertion is absent, changed or ambiguous          | refuse  |
| L05  | a clause witness is skipped, compile-only or not passed    | refuse  |
| L06  | a witness disagrees with its receipt's source identity     | refuse  |
| L07  | a clause-complete case leaves an oracle or control unbound | refuse  |
| L08  | a clause-complete case does not list executed/open slices  | refuse  |
| L09  | acceptance claimed while a requirement or gate is open     | refuse  |
| L10  | a platform-pending case has no written reason              | refuse  |
| L11  | an evidence entry changed after it was registered          | refuse  |
| L12  | a product gap has no reason, follow-up or ignored reproducer | refuse |
| L13  | group, binding or evidence identities collide               | refuse |
| L14  | not-applicable without a reason or an executed refusal proof | refuse |
| L15  | a symbols-v1 catalog contains legacy or unknown locations | refuse  |

Evidence is produced by two subcommands, never by hand:

    record --id ID --scope TEXT [--require-case CASE]... [--env NAME=VALUE]... -- ARGV...
    bind --id BID --name TEST --source PATH --evidence ID --case CASE --package P
         --target T --covers CASE_ID [--oracle N]... [--negative-control] --review TEXT

``record`` runs ARGV (a verbose unittest run or a cargo nextest run), keeps its
log and receipt under ``target/session-acceptance-evidence/ID/`` and appends a
registry entry with exactly the fields E11/E12/E15 carry. ``bind`` locates the
function and fingerprints its assertions, cites the evidence and the executed
case, adds the id to the covered case and refuses unless the whole ledger still
validates. Evidence state and slices stay a reviewed edit. ``record`` refuses:

| Code | Cause                                                       |
| ---- | ----------------------------------------------------------- |
| R01  | the tree is dirty (source.dirty_digest is only ever empty)  |
| R02  | the command exited non-zero or a case failed                |
| R03  | zero cases executed                                         |
| R04  | a --require-case did not execute and pass                   |
| R05  | HEAD or the tree changed while the command ran              |
| R06  | the id or its receipt directory already exists              |
| R07  | the log does not name every case its summary counts         |

Every refusal is printed with its next step (``remedy``). One cause is purely
mechanical: an edit above a bound test moves its definition and assertions to
other lines (L03 ``... is not NAME`` / L04 ``... is not an assertion``).
``--fix`` re-points such a binding at the one definition of the same name in the
same file, and each cited assertion at the line a diff of the file against HEAD
moves it to (an edited line: the same text nearest its old place; when neither
holds, every assertion line of the body, as ``bind`` derives them). It never
renames a binding, changes a path, evidence, witness, state or count, and
refuses (writing nothing for that binding):

| Code | Cause                                                       |
| ---- | ----------------------------------------------------------- |
| X01  | the bound name is not defined exactly once in its file      |
| X02  | the relocated test body has no assertion line to cite       |
| X03  | a cited line was no assertion at HEAD either (a choice)     |
"""

from __future__ import annotations

import argparse
import ast
import copy
import difflib
import hashlib
import json
import os
import platform
import re
import subprocess
import sys
import tempfile
import time
from collections import Counter
from functools import lru_cache
from pathlib import Path

from xml.etree import ElementTree

import _crate_boundary_workspace as rust_source

ROOT = Path(__file__).resolve().parents[2]
LEDGER = Path("docs/design/session-execution-test-acceptance")

# Legacy states keep the meaning the calibration gave them. The two new states
# are the only ones a clause binding can produce.
LEGACY_STATES = frozenset({
    "design_only", "current_subset", "source_binding_only", "historical_subset",
    "aggregate_subset_only",
})
CLAUSE_COMPLETE = "current_clause_complete"
PLATFORM_PENDING = "platform_pending"
# The product does not yet satisfy an oracle: a reproducer exists, is ignored
# with its reason, and is never counted as execution evidence.
PRODUCT_GAP = "product_gap"
# The mode is not offered here; an executed test proves the capability is
# refused, never that the behaviour passed.
NOT_APPLICABLE = "not_applicable"
STATES = LEGACY_STATES | {CLAUSE_COMPLETE, PLATFORM_PENDING, PRODUCT_GAP, NOT_APPLICABLE}
CLAUSE_RELATION = "covers_case_clauses"
GAP_RELATION = "reproduces_product_gap"
# A Rust reproducer is `#[ignore = "product gap: ..."]`; a Python one is a
# `skip*` decorator whose reason starts the same way.
IGNORED = re.compile(r'#\[ignore\s*=\s*"product gap:|@unittest\.skip\w*\(.*"product gap:')
GATE_GROUPS = ("T00", "T34", "T35", "T36")
ACCEPTED = frozenset({"accepted_in_scope"})
# Text that proves something was checked. A helper whose name only says
# "check" does not count; the cited line has to be the assertion itself.
ASSERTION = re.compile(
    r"\b(?:assert(?:_eq|_ne|_matches)?!|prop_assert(?:_eq|_ne)?!|panic!|unreachable!|compile_fail|assert_\w+(?:::<[^>]*>)?\(|"
    r"self\.assert\w+\(|assert\s|assert\.\w+\(|expect\()"
)
COMPILE_ONLY = re.compile(r"(?:--no-run\b|\bcargo\s+(?:check|build)\b)")
# A Rust `fn` or Python `def`; a test named only by a string (TS/JS/shell)
# must still appear verbatim in its file.
DEFINITION = r"\b(?:fn|def)\s+{name}\s*[<(]"


def _load(root: Path) -> dict:
    ledger = root / LEDGER
    catalog = json.loads((ledger / "catalog.json").read_text(encoding="utf-8"))
    data = {"catalog": catalog, "groups": [], "bindings": [], "evidence_registry": []}
    for part in catalog["parts"]:
        value = json.loads((ledger / part["file"]).read_text(encoding="utf-8"))
        data[part["key"]] += value
    return data


def entry_digest(entry: dict) -> str:
    body = {key: value for key, value in entry.items() if key != "entry_sha256"}
    return hashlib.sha256(json.dumps(body, sort_keys=True, ensure_ascii=False).encode()).hexdigest()


def _cases(data: dict):
    for group in data["groups"]:
        for case in group["cases"]:
            yield group, case


def _source_lines(root: Path, path: str, cache: dict) -> list[str] | None:
    if path not in cache:
        file = root / path
        cache[path] = file.read_text(encoding="utf-8").splitlines() if file.is_file() else None
    return cache[path]


def _defines(lines: list[str], path: str, name: str) -> bool:
    regex = re.compile(DEFINITION.format(name=re.escape(name)))
    if any(regex.search(line) for line in lines):
        return True
    return not path.endswith((".rs", ".py")) and any(name in line for line in lines)


@lru_cache(maxsize=32)
def _rust_functions(text: str) -> list[tuple[str, int, int, int]]:
    syntax = rust_source.rust_syntax(text)
    bodies = []
    for match in re.finditer(r"\bfn\s+(\w+)\s*[<(]", syntax):
        end = rust_source._rust_item_end(syntax, match.start())
        opening = None if end is None else rust_source._rust_body_start(syntax, match.end(), end)
        if opening is not None:
            bodies.append((match[1], match.start(), opening, end))
    return bodies


def _rust_function_bodies(text: str, name: str) -> list[tuple[int, int, int]]:
    return [(start, opening, end) for function, start, opening, end in _rust_functions(text) if function == name]


@lru_cache(maxsize=32)
def _python_functions(text: str) -> list[tuple[str, ast.AST]]:
    result = []
    def visit(node, prefix):
        named = isinstance(node, (ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef))
        name = ".".join((*prefix, node.name)) if named else ""
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            result.append((name, node))
        for child in ast.iter_child_nodes(node):
            visit(child, (*prefix, node.name) if named else prefix)
    visit(ast.parse(text), ())
    return result


# The parse takes about a second; this bound only stops a hung parser. At 30 s
# it fired under host load (load 80-100, 5G available, 2026-11-19) and the
# ledger read a slow host as an unparsable source (L02).
JAVASCRIPT_PARSE_BOUND_SECONDS = 300


class HostRefused(Exception):
    """The host could not run a pinned tool in time; the ledger was not judged."""


@lru_cache(maxsize=32)
def _javascript_index(text: str) -> dict:
    # Reuse the repository's pinned TypeScript parser; quoted code and comments
    # must never become assertions. Parse only, without running the cited E2E.
    try:
        result = subprocess.run(["node", str(ROOT / "scripts/ci/session_acceptance_source.mjs")],
                                input=text, text=True, encoding="utf-8", capture_output=True,
                                timeout=JAVASCRIPT_PARSE_BOUND_SECONDS)
        if result.returncode:
            raise ValueError(result.stderr.strip())
        return json.loads(result.stdout)
    except subprocess.TimeoutExpired as error:
        # Not a verdict on the source: _environment_failure.py names this line
        # and check-all turns the step into a 75 refusal that land.py retries.
        raise HostRefused(f"awaken-host-refusal: the pinned JavaScript parser did not answer within "
                          f"{error.timeout:g}s; the ledger was not judged") from error
    except (OSError, ValueError) as error:
        raise Refused(f"L02 JavaScript source could not be parsed with the pinned repository tools: {error}") from error


def _function_spans(lines: list[str], path: str, name: str) -> list[tuple[int, int]]:
    """Exact function bodies; comments and quoted function names are not definitions."""
    if not isinstance(name, str) or not name:
        return []
    text = "\n".join(lines)
    if path.endswith(".py"):
        try:
            functions = _python_functions(text)
        except SyntaxError:
            return []
        return [(node.lineno, node.end_lineno) for qualified, node in functions
                if qualified == name or "." not in name and node.name == name]
    if path.endswith((".mjs", ".js")):
        return [(node["line"], node["end_line"]) for node in _javascript_index(text)["functions"]
                if node["function"] == name]
    if not path.endswith(".rs"):
        return []
    return [(text.count("\n", 0, start) + 1, text.count("\n", 0, end) + 1)
            for start, _opening, end in _rust_function_bodies(text, name)]


def _rust_assertion_digest(text: str) -> str:
    """Ignore formatting/comments, preserving every string and character literal byte."""
    text = rust_source.rust_without_comments(text)
    parts, cursor = [], 0
    while cursor < len(text):
        match = rust_source._RUST_LEXEME_START.search(text, cursor)
        if match is None:
            parts.append(re.sub(r"\s+", "", text[cursor:]))
            break
        start = match.start()
        parts.append(re.sub(r"\s+", "", text[cursor:start]))
        end = rust_source._raw_string_end(text, start)
        if end is None and text[start] == '"':
            end = rust_source._quoted_string_end(text, start)
        if end is None and text[start] == "'":
            end = rust_source._character_literal_end(text, start)
        end = end if end is not None else start + 1
        parts.append(text[start:end])
        cursor = end
    canonical = "".join(parts)
    if canonical[-2:-1] == "," and canonical[-1:] in (")", "]", "}"):
        canonical = canonical[:-2] + canonical[-1]
    return hashlib.sha256(canonical.encode("utf-8")).hexdigest()


def _rust_declaration_prefix(syntax: str) -> bool:
    syntax = syntax.strip()
    while syntax.startswith("#"):
        end = rust_source._outer_attribute_end(syntax, 0)
        if end is None:
            return False
        syntax = syntax[end:].strip()
    return re.fullmatch(r"(?:(?:pub(?:\s*\([^)]*\))?|async|const|unsafe)\s*)*", syntax) is not None


def _rust_test_identity(text: str, function: str) -> tuple[str, list[str]]:
    """The current test's body and attached attributes, independent of file layout."""
    bodies = _rust_function_bodies(text, function)
    if len(bodies) != 1:
        return "", []
    start, _opening, end = bodies[0]
    syntax = rust_source.rust_syntax(text)
    modifiers = re.search(r"(?:(?:pub(?:\s*\([^)]*\))?|async|const|unsafe)\s+)+$", syntax[:start])
    declaration = modifiers.start() if modifiers else start
    attributes = []
    for match in re.finditer(r"#\s*\[", syntax[:start]):
        through = rust_source._outer_attribute_end(syntax, match.start())
        if through is not None and _rust_declaration_prefix(syntax[through:start]):
            attributes.append(syntax[match.start():through])
    return _rust_assertion_digest(text[declaration:end]), attributes


def _rust_doc_assertions(text: str, function: str) -> list[dict]:
    bodies = _rust_function_bodies(text, function)
    if len(bodies) != 1:
        return []
    start = bodies[0][0]
    groups = list(re.finditer(r"(?m)(?:^[ \t]*///[^\n]*(?:\n|$))+", text[:start]))
    if not groups:
        return []
    group = groups[-1]
    if not _rust_declaration_prefix(rust_source.rust_syntax(text[group.end():start])):
        return []
    doc = re.sub(r"(?m)^[ \t]*/// ?", "", group[0])
    anchors = []
    for block in re.finditer(r"(?m)^```(compile_fail[^\n]*)\n(.*?)^```", doc, re.DOTALL):
        digest = hashlib.sha256((block[1].strip() + ":" + _rust_assertion_digest(block[2])).encode()).hexdigest()
        anchors.append({"line": text.count("\n", 0, group.start()) + doc.count("\n", 0, block.start()) + 1,
                        "function": function, "assertion_sha256": digest})
    return anchors


def _assertion_anchors(lines: list[str], path: str, function: str) -> list[dict]:
    text = "\n".join(lines)
    if path.endswith((".mjs", ".js")):
        parsed = _javascript_index(text)
        if function != "<module>" and len(_function_spans(lines, path, function)) != 1:
            return []
        return [node for node in parsed["assertions"] if node["function"] == function]
    spans = _function_spans(lines, path, function)
    if len(spans) != 1:
        return []
    first, last = spans[0]
    anchors = []
    if path.endswith(".py"):
        tree = ast.parse(text)
        parents = {child: node for node in ast.walk(tree) for child in ast.iter_child_nodes(node)}
        target = next(node for node in ast.walk(tree)
                      if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.lineno == first)
        for node in ast.walk(tree):
            if not (first <= getattr(node, "lineno", 0) <= last):
                continue
            if isinstance(node, ast.Call) and ASSERTION.search(ast.unparse(node.func) + "("):
                assertion = parents[node] if isinstance(parents.get(node), ast.Expr) else node
            elif isinstance(node, ast.Assert):
                assertion = node
            else:
                continue
            current = parents.get(node)
            while current is not None and not isinstance(current, (ast.FunctionDef, ast.AsyncFunctionDef)):
                current = parents.get(current)
            if current is not target:
                continue
            digest = hashlib.sha256(ast.dump(assertion, include_attributes=False).encode("utf-8")).hexdigest()
            context, current = [], parents.get(assertion)
            while current is not None and not isinstance(current, (ast.FunctionDef, ast.AsyncFunctionDef)):
                if isinstance(current, (ast.If, ast.For, ast.AsyncFor, ast.While, ast.With, ast.AsyncWith, ast.ExceptHandler)):
                    header = copy.copy(current)
                    for field in ("body", "orelse", "finalbody"):
                        if hasattr(header, field):
                            setattr(header, field, [])
                    context.append(ast.dump(header, include_attributes=False))
                current = parents.get(current)
            anchors.append({"line": assertion.lineno, "end_line": assertion.end_lineno,
                            "function": function, "assertion_sha256": digest,
                            "context_sha256": hashlib.sha256(json.dumps(context).encode()).hexdigest()})
    else:
        syntax = rust_source.rust_syntax(text)
        _start, offset, through = _rust_function_bodies(text, function)[0]
        for match in ASSERTION.finditer(syntax, offset, through):
            opening = match.end() if syntax[match.end() - 1] != "(" else match.end() - 1
            while opening < len(syntax) and syntax[opening].isspace():
                opening += 1
            if opening >= len(syntax) or syntax[opening] not in "([{":
                continue
            delimiter = syntax[opening]
            end = rust_source._balanced_end(syntax, opening, delimiter, {"(": ")", "[": "]", "{": "}"}[delimiter])
            if end is not None:
                anchors.append({"line": syntax.count("\n", 0, match.start()) + 1,
                                "function": function,
                                "assertion_sha256": _rust_assertion_digest(text[match.start():end])})
        anchors += _rust_doc_assertions(text, function)
    return anchors


def _witness_errors(binding: dict, registry: dict, root: Path) -> list[str]:
    errors = []
    for witness in binding["execution_witnesses"]:
        evidence = registry.get(witness["evidence"])
        where = f"{binding['id']} witness {witness.get('case')}"
        if evidence is None:
            errors.append(f"L02 {where} cites unknown evidence {witness['evidence']}")
            continue
        if witness.get("source_head") and witness["source_head"] != evidence["source"]["head"]:
            errors.append(f"L06 {where} source {witness['source_head']} differs from "
                          f"{evidence['id']} {evidence['source']['head']}")
        if bool(witness.get("historical")) != bool(evidence.get("historical")):
            errors.append(f"L06 {where} historical flag differs from {evidence['id']}")
        if binding["relation"] != CLAUSE_RELATION:
            continue
        if witness.get("result") != "passed" or witness.get("skipped") or not evidence.get("passed"):
            errors.append(f"L05 {where} is not a passed, unskipped execution")
        if COMPILE_ONLY.search(" ".join(evidence.get("argv", []))):
            errors.append(f"L05 {where} rests on a compile-only command")
        if evidence.get("historical") and not witness.get("inheritance_review"):
            # A historical receipt is retained, never relabelled; inheriting it
            # needs a per-input review recorded beside the witness.
            errors.append(f"L06 {where} inherits historical {evidence['id']} without an input review")
        receipt = root / evidence.get("receipt", "")
        if evidence.get("receipt") and receipt.is_file():
            recorded = json.loads(receipt.read_text(encoding="utf-8"))
            if hashlib.sha256(receipt.read_bytes()).hexdigest() != evidence["receipt_sha256"]:
                errors.append(f"L06 {evidence['id']} receipt bytes differ from receipt_sha256")
            if recorded.get("source", {}).get("head") != evidence["source"]["head"]:
                errors.append(f"L06 {evidence['id']} receipt source differs from the registry")
            executed = set(recorded.get("executed", []))
            if witness["case"] not in executed:
                errors.append(f"L05 {where} is absent from the receipt's executed cases")
    return errors


def _binding_errors(binding: dict, registry: dict, root: Path, cache: dict, symbols: bool = False) -> list[str]:
    errors = []
    for location in binding["source_locations"]:
        lines = _source_lines(root, location["path"], cache)
        if lines is None:
            errors.append(f"L02 {binding['id']} source {location['path']} is absent")
        elif location.get("statement_sha256") and location["path"].endswith((".mjs", ".js")):
            statements = _javascript_index("\n".join(lines))["statements"]
            matches = [node for node in statements if node["statement_sha256"] == location["statement_sha256"]
                       and any(binding["name"] in literal for literal in node["literals"])]
            if len(matches) != 1:
                errors.append(f"L03 {binding['id']} {location['path']} does not uniquely define {binding['name']}")
        elif not _defines(lines, location["path"], binding["name"]):
            errors.append(f"L03 {binding['id']} {location['path']} does not define {binding['name']}")
        elif location.get("function") or binding["relation"] == CLAUSE_RELATION:
            function = location.get("function")
            if function is not None:
                if (not isinstance(function, str) or function.rsplit(".", 1)[-1] != binding["name"]
                        or len(_function_spans(lines, location["path"], function)) != 1):
                    errors.append(f"L03 {binding['id']} {location['path']} does not uniquely define {binding['name']}")
            else:
                line = location.get("line", 0)
                if not (0 < line <= len(lines)) or binding["name"] not in lines[line - 1]:
                    errors.append(f"L03 {binding['id']} {location['path']}:{line} is not {binding['name']}")
        if symbols and ("line" in location or not (location.get("function") or location.get("statement_sha256"))):
            errors.append(f"L15 {binding['id']} source must use a symbol or statement anchor, without a line number")
        if symbols and "statement_sha256" in location and (location.get("function") or not location["path"].endswith((".mjs", ".js"))):
            errors.append(f"L15 {binding['id']} statement anchors are only valid for named JavaScript cases")
    if binding["relation"] == GAP_RELATION:
        for location in binding["source_locations"]:
            lines = _source_lines(root, location["path"], cache) or []
            spans = _function_spans(lines, location["path"], location.get("function", ""))
            line = spans[0][0] if len(spans) == 1 else location.get("line", 0)
            window = lines[max(0, line - 4):line]
            if not any(IGNORED.search(text) for text in window):
                errors.append(f"L12 {binding['id']} reproducer is not ignored as a product gap")
        if binding["execution_witnesses"]:
            errors.append(f"L12 {binding['id']} counts a gap reproducer as execution evidence")
    sites = binding.get("assertion_locations", [])
    if binding["relation"] == CLAUSE_RELATION or symbols:
        if not sites and binding["relation"] == CLAUSE_RELATION:
            errors.append(f"L04 {binding['id']} cites no assertion")
        for site in sites:
            lines = _source_lines(root, site["path"], cache)
            if symbols and ("line" in site or not site.get("function") or not site.get("assertion_sha256")):
                errors.append(f"L15 {binding['id']} assertion must use a function and syntax digest, without a line number")
            if "function" in site or "assertion_sha256" in site:
                key = (site["path"], site.get("function"))
                if key not in cache:
                    cache[key] = _assertion_anchors(lines or [], site["path"], site.get("function", ""))
                matches = [anchor for anchor in cache[key]
                           if anchor["assertion_sha256"] == site.get("assertion_sha256")
                           and ("context_sha256" not in site or anchor.get("context_sha256") == site["context_sha256"])]
                expected = site.get("occurrences", 1)
                if type(expected) is not int or expected < 1 or len(matches) != expected:
                    errors.append(f"L04 {binding['id']} {site['path']}::{site.get('function')} does not uniquely contain the cited assertion")
                continue
            line = site.get("line", 0)
            if lines is None or not (0 < line <= len(lines)) or not ASSERTION.search(lines[line - 1]):
                errors.append(f"L04 {binding['id']} {site['path']}:{line} is not an assertion")
        if binding["relation"] == CLAUSE_RELATION and not binding["execution_witnesses"]:
            errors.append(f"L05 {binding['id']} has no execution witness")
    return errors + _witness_errors(binding, registry, root)


def _case_errors(case: dict, bindings: dict, gates_closed: bool) -> list[str]:
    errors = []
    state = case["evidence_state"]
    if state not in STATES:
        errors.append(f"L01 {case['id']} has unknown evidence state {state}")
    for binding_id in case["binding_ids"]:
        if binding_id not in bindings:
            errors.append(f"L02 {case['id']} binds unknown {binding_id}")
    clause = [bindings[b] for b in case["binding_ids"]
              if b in bindings and bindings[b]["relation"] == CLAUSE_RELATION
              and case["id"] in bindings[b].get("covers", {})]
    if state == CLAUSE_COMPLETE:
        covered = {index for b in clause for index in b["covers"][case["id"]].get("oracles", [])}
        missing = sorted(set(range(len(case["oracles"]))) - covered)
        if missing:
            errors.append(f"L07 {case['id']} oracles {missing} have no clause binding")
        if not any(b["covers"][case["id"]].get("negative_control") for b in clause):
            errors.append(f"L07 {case['id']} negative control has no clause binding")
        slices = case.get("slices") or {}
        if not slices.get("executed") or "unaccepted" not in slices:
            errors.append(f"L08 {case['id']} does not list executed and unaccepted slices")
    elif state == PLATFORM_PENDING:
        if not case.get("platform_pending_reason"):
            errors.append(f"L10 {case['id']} is platform pending without a reason")
    elif state == NOT_APPLICABLE:
        executed_refusal = [b for b in clause if b["execution_witnesses"]]
        if not case.get("not_applicable_reason") or not executed_refusal:
            errors.append(f"L14 {case['id']} is not applicable without a reason or an executed refusal proof")
    elif state == PRODUCT_GAP:
        gap = case.get("product_gap") or {}
        reproducers = [bindings[b] for b in case["binding_ids"]
                       if b in bindings and bindings[b]["relation"] == GAP_RELATION]
        if not gap.get("reason") or not gap.get("follow_up") or not reproducers:
            errors.append(f"L12 {case['id']} product gap lacks a reason, follow-up or reproducer")
    elif clause:
        # A clause binding may support a subset; it never upgrades design_only.
        if state == "design_only":
            errors.append(f"L01 {case['id']} keeps design_only while bound to clause tests")
    if case["acceptance_state"] in ACCEPTED:
        open_slices = (case.get("slices") or {}).get("unaccepted", ["unknown"])
        if state != CLAUSE_COMPLETE or open_slices or not case.get("acceptance_scope") or not gates_closed:
            errors.append(f"L09 {case['id']} claims acceptance while a requirement is open")
    return errors


def ledger_errors(data: dict, root: Path = ROOT, frozen: dict | None = None) -> list[str]:
    # Refuse ambiguous identity before any dictionary can silently hide it.
    collisions = [f"L13 {kind} has duplicate identity {identity}"
                  for kind in ("groups", "bindings", "evidence_registry")
                  for identity, count in Counter(row["id"] for row in data[kind]).items()
                  if count > 1]
    if collisions:
        return sorted(collisions)
    bindings = {b["id"]: b for b in data["bindings"]}
    registry = {e["id"]: e for e in data["evidence_registry"]}
    cache: dict = {}
    errors = []
    if data["catalog"].get("binding_format") not in (None, "symbols-v1"):
        errors.append("L15 catalog has an unknown binding format")
    tally = Counter(case["evidence_state"] for _group, case in _cases(data))
    counts = data["catalog"]["counts"]
    if dict(tally) != {k: v for k, v in counts["case_evidence_states"].items() if v}:
        errors.append(f"L01 case_evidence_states {counts['case_evidence_states']} != {dict(tally)}")
    if sum(tally.values()) != counts["scenarios"]:
        errors.append(f"L01 scenarios {counts['scenarios']} != {sum(tally.values())}")
    accepted = sum(case["acceptance_state"] in ACCEPTED for _g, case in _cases(data))
    if accepted != counts["fully_accepted_scenarios"]:
        errors.append(f"L01 fully_accepted_scenarios {counts['fully_accepted_scenarios']} != {accepted}")
    gates_closed = all(case["evidence_state"] == CLAUSE_COMPLETE
                       for group, case in _cases(data) if group["id"] in GATE_GROUPS)
    for group, case in _cases(data):
        if _source_lines(root, group["entrypoint"], cache) is None:
            errors.append(f"L02 {group['id']} entrypoint {group['entrypoint']} is absent")
        errors += _case_errors(case, bindings, gates_closed)
    for binding in data["bindings"]:
        try:
            errors += _binding_errors(binding, registry, root, cache,
                                      data["catalog"].get("binding_format") == "symbols-v1")
        except Refused as refusal:
            errors.append(f"{refusal} ({binding['id']})")
    for entry in data["evidence_registry"]:
        recorded = entry.get("entry_sha256")
        if recorded is not None and recorded != entry_digest(entry):
            errors.append(f"L11 {entry['id']} changed after registration")
        if frozen and entry["id"] in frozen and frozen[entry["id"]] != entry_digest(entry):
            errors.append(f"L11 {entry['id']} differs from the committed registry")
    return sorted(dict.fromkeys(errors))


def committed_registry(root: Path, revision: str = "HEAD") -> dict:
    """Freeze the declared commitments from every registry part at the base."""
    import formal_sources

    def show(path: Path):
        result = subprocess.run(["git", "-C", str(root), "show", f"{revision}:{path.as_posix()}"],
                                capture_output=True, check=False,
                                env=formal_sources.detached_git_environment())
        return json.loads(result.stdout.decode("utf-8")) if result.returncode == 0 else None

    catalog = show(LEDGER / "catalog.json")
    parts = ([part["file"] for part in catalog["parts"] if part["key"] == "evidence_registry"]
             if catalog is not None else ["evidence-registry.json"])
    frozen = {}
    for part in parts:
        entries = show(LEDGER / part)
        if entries is None:
            continue
        for entry in entries:
            identity = entry["id"]
            # The declared digest commits the original registration. Freezing
            # an already-corrupted body would require preserving corruption.
            # A duplicate base identity cannot supply an unambiguous commitment.
            frozen[identity] = (None if identity in frozen else
                                entry.get("entry_sha256", entry_digest(entry)))
    return frozen


def _fixture(root: Path) -> dict:
    (root / "src").mkdir(parents=True)
    (root / "src/lib.rs").write_text(
        "fn real_case() {\n    let x = 1;\n    assert_eq!(x, 1);\n}\n"
        "fn named_only() {\n    let _ = 1;\n}\n"
        "#[test]\n#[ignore = \"product gap: fixture\"]\nfn gap_case() {\n    assert!(false);\n}\n",
        encoding="utf-8")
    receipt = root / "target/receipt.json"
    receipt.parent.mkdir()
    receipt.write_text(json.dumps({"source": {"head": "a" * 40}, "executed": ["lib::real_case"]}),
                       encoding="utf-8")
    evidence = {"id": "E90", "receipt": "target/receipt.json",
                "receipt_sha256": hashlib.sha256(receipt.read_bytes()).hexdigest(),
                "source": {"head": "a" * 40}, "passed": True, "historical": False,
                "argv": ["cargo", "nextest", "run", "-E", "test(real_case)"]}
    evidence["entry_sha256"] = entry_digest(evidence)
    binding = {"id": "B900", "name": "real_case", "relation": CLAUSE_RELATION,
               "source_locations": [{"path": "src/lib.rs", "line": 1}],
               "assertion_locations": [{"path": "src/lib.rs", "line": 3}],
               "covers": {"T00-C01": {"oracles": [0, 1], "negative_control": True}},
               "execution_witnesses": [{"evidence": "E90", "case": "lib::real_case", "result": "passed",
                                        "skipped": False, "source_head": "a" * 40, "historical": False}]}
    case = {"id": "T00-C01", "oracles": ["o1", "o2"], "binding_ids": ["B900"],
            "evidence_state": CLAUSE_COMPLETE, "acceptance_state": "pending", "acceptance_scope": None,
            "slices": {"executed": ["windows-msvc"], "unaccepted": ["linux"]}}
    return {"catalog": {"counts": {"scenarios": 1, "fully_accepted_scenarios": 0,
                                   "case_evidence_states": {CLAUSE_COMPLETE: 1}}},
            "groups": [{"id": "T00", "entrypoint": "src/lib.rs", "cases": [case]}],
            "bindings": [binding], "evidence_registry": [evidence]}


def _mutations():
    """Each mutation breaks one invariant; the named code must refuse it."""
    def case(d): return d["groups"][0]["cases"][0]
    def bind(d): return d["bindings"][0]
    def wit(d): return bind(d)["execution_witnesses"][0]

    def rename(d): bind(d)["name"] = "renamed_case"
    def name_only(d):
        bind(d)["name"] = "named_only"
        bind(d)["source_locations"][0]["line"] = 5
        bind(d)["assertion_locations"] = []
    def fake_site(d):
        bind(d)["name"] = "named_only"
        bind(d)["source_locations"][0]["line"] = 5
        bind(d)["assertion_locations"] = [{"path": "src/lib.rs", "line": 6}]
    def skipped(d): wit(d)["skipped"] = True
    def no_run(d):
        e = d["evidence_registry"][0]
        e["argv"].append("--no-run")
        e["entry_sha256"] = entry_digest(e)
    def rewritten(d):
        e = d["evidence_registry"][0]
        e["source"]["head"] = "b" * 40
        wit(d)["source_head"] = "b" * 40
        e["entry_sha256"] = entry_digest(e)
    def edited(d): d["evidence_registry"][0]["source"]["head"] = "c" * 40
    def inherited(d):
        e = d["evidence_registry"][0]
        e["historical"] = True
        wit(d)["historical"] = True
        e["entry_sha256"] = entry_digest(e)
    def unexecuted(d): wit(d)["case"] = "lib::other_case"
    def oracle_gap(d): bind(d)["covers"]["T00-C01"]["oracles"] = [0]
    def control_gap(d): bind(d)["covers"]["T00-C01"]["negative_control"] = False
    def slices_gap(d): case(d)["slices"] = {"executed": []}
    def accepted(d):
        case(d)["acceptance_state"] = "accepted_in_scope"
        d["catalog"]["counts"]["fully_accepted_scenarios"] = 1
    def count_total(d): d["catalog"]["counts"]["case_evidence_states"] = {CLAUSE_COMPLETE: 2}
    def pending_reason(d): case(d)["evidence_state"] = PLATFORM_PENDING; \
        d["catalog"]["counts"]["case_evidence_states"] = {PLATFORM_PENDING: 1}
    def upgraded(d): case(d)["evidence_state"] = "design_only"; \
        d["catalog"]["counts"]["case_evidence_states"] = {"design_only": 1}
    def missing_path(d): bind(d)["source_locations"][0]["path"] = "src/moved.rs"
    def gap_unignored(d):
        case(d)["evidence_state"] = PRODUCT_GAP
        case(d)["product_gap"] = {"reason": "r", "follow_up": "f"}
        d["catalog"]["counts"]["case_evidence_states"] = {PRODUCT_GAP: 1}
        bind(d)["relation"] = GAP_RELATION
    def na_unproven(d):
        case(d)["evidence_state"] = NOT_APPLICABLE
        case(d)["not_applicable_reason"] = "mode not offered"
        d["catalog"]["counts"]["case_evidence_states"] = {NOT_APPLICABLE: 1}
        bind(d)["execution_witnesses"] = []

    def gap_unreasoned(d):
        gap_unignored(d)
        case(d)["product_gap"] = {"reason": "r"}
    return (("L03", rename), ("L04", name_only), ("L04", fake_site), ("L05", skipped),
            ("L05", no_run), ("L06", rewritten), ("L11", edited), ("L06", inherited), ("L05", unexecuted),
            ("L07", oracle_gap), ("L07", control_gap), ("L08", slices_gap), ("L09", accepted),
            ("L01", count_total), ("L10", pending_reason), ("L01", upgraded), ("L02", missing_path),
            ("L12", gap_unignored), ("L12", gap_unreasoned), ("L14", na_unproven))


def self_test() -> int:
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        base = _fixture(root)
        frozen = {e["id"]: entry_digest(e) for e in base["evidence_registry"]}
        positive = ledger_errors(base, root, frozen)
        if positive:
            print(f"self-test: the valid ledger was refused: {positive}", file=sys.stderr)
            return 1
        failures = 0
        for code, mutate in _mutations():
            data = copy.deepcopy(base)
            mutate(data)
            found = ledger_errors(data, root, frozen)
            if not any(error.startswith(code) for error in found):
                print(f"self-test: {mutate.__name__} was not refused with {code}: {found}", file=sys.stderr)
                failures += 1
        # Acceptance while every requirement is met and the gates are closed is
        # the one admitted claim; an open slice keeps it refused (above).
        data = copy.deepcopy(base)
        data["groups"][0]["cases"][0].update(acceptance_state="accepted_in_scope",
                                             acceptance_scope="windows-msvc", slices={"executed": ["w"], "unaccepted": []})
        data["catalog"]["counts"]["fully_accepted_scenarios"] = 1
        if ledger_errors(data, root, frozen):
            print("self-test: a fully closed case was refused", file=sys.stderr)
            failures += 1
        # A recorded gap with an ignored reproducer and no evidence is admitted.
        data = copy.deepcopy(base)
        case = data["groups"][0]["cases"][0]
        case.update(evidence_state=PRODUCT_GAP, product_gap={"reason": "r", "follow_up": "f"})
        data["catalog"]["counts"]["case_evidence_states"] = {PRODUCT_GAP: 1}
        data["bindings"][0].update(name="gap_case", relation=GAP_RELATION, execution_witnesses=[],
                                   source_locations=[{"path": "src/lib.rs", "line": 10}])
        if ledger_errors(data, root, frozen):
            print(f"self-test: a recorded product gap was refused: {ledger_errors(data, root, frozen)}", file=sys.stderr)
            failures += 1
    return 1 if failures else 0


EVIDENCE_DIRECTORY = Path("target/session-acceptance-evidence")


class Refused(Exception):
    """A recording or binding the ledger must not receive; the message names the rule."""


def run_recordable(root: Path, argv: list[str], environment: dict[str, str], evidence: Path):
    """Run a supported test entry point and read its runner-owned verdicts."""
    if not argv:
        raise Refused("R07 a test command is required")
    scripts = Path(__file__).resolve().parent
    executable = Path(argv[0]).stem.lower()
    nextest = executable == "cargo" and argv[1:3] == ["nextest", "run"]
    report = evidence / "unittest.json"
    if nextest:
        command = [sys.executable, str(scripts / "nextest_execution.py"),
                   "run", "--evidence", str(evidence), "--", *argv[3:]]
    elif re.fullmatch(r"python(?:\d+(?:\.\d+)?)?", executable) and (
            argv[1:3] == ["-m", "unittest"] or len(argv) > 1 and argv[1].endswith(".py")):
        command = [argv[0], str(scripts / "_acceptance_unittest.py"), str(report), *argv[1:]]
    else:
        raise Refused("R07 use a Python unittest entry point or cargo nextest run")

    completed = subprocess.run(command, cwd=root, env={**os.environ, **environment},
                               stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                               stderr=subprocess.STDOUT, check=False)
    log = completed.stdout
    cases, total = {}, None
    try:
        if nextest:
            runner_log = evidence / "results.log"
            if runner_log.is_file():
                log = runner_log.read_bytes()
            result = json.loads((evidence / "results.json").read_bytes())
            if result["status"] == "passed" and completed.returncode == 0:
                junit = ElementTree.parse(evidence / "junit.xml")
                names = [f"{row.attrib['classname']} {row.attrib['name']}"
                         for row in junit.iter("testcase")]
                cases, total = dict.fromkeys(names, "passed"), len(names)
        else:
            result = json.loads(report.read_bytes())
            cases, total = result["cases"], result["total"]
    except (OSError, ValueError, KeyError, TypeError, ElementTree.ParseError):
        pass
    return completed.returncode, log, cases, total


def _write_json(path: Path, value) -> None:
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def _part_files(root: Path, key: str) -> list[Path]:
    catalog = json.loads((root / LEDGER / "catalog.json").read_text(encoding="utf-8"))
    return [root / LEDGER / part["file"] for part in catalog["parts"] if part["key"] == key]


def record_evidence(root: Path, evidence_id: str, scope: str, argv: list[str],
                    required: tuple[str, ...] = (), environment: dict[str, str] | None = None) -> dict:
    """Run ``argv``, keep its log and receipt, and append the registry entry it proves."""
    import formal_sources

    if any(entry["id"] == evidence_id for entry in _load(root)["evidence_registry"]):
        raise Refused(f"R06 evidence {evidence_id} is already registered; choose a new id")
    directory = root / EVIDENCE_DIRECTORY / evidence_id
    if directory.exists():
        raise Refused(f"R06 {directory.relative_to(root)} exists; evidence is never overwritten")
    before = formal_sources.source_facts(root)
    if before["status"]:
        raise Refused("R01 the tree is dirty; a receipt binds a commit, so commit or stash first:\n"
                      + before["status"].decode("utf-8", "replace"))
    environment = dict(environment or {})
    started = time.monotonic()
    with tempfile.TemporaryDirectory() as scratch:
        runner = Path(scratch)
        status, log, verdicts, total = run_recordable(root, argv, environment, runner)
        reports = {name: (runner / name).read_bytes() for name in
                   ("unittest.json", "list.json", "junit.xml", "results.json")
                   if (runner / name).is_file()}
    seconds = round(time.monotonic() - started, 1)
    after = formal_sources.source_facts(root)
    skipped = sum(case == "skipped" for case in verdicts.values())
    executed = sorted(case for case, verdict in verdicts.items() if verdict == "passed")
    failed = sorted(case for case, verdict in verdicts.items() if verdict == "failed")
    refusals = []
    if (after["revision"], after["status"]) != (before["revision"], before["status"]):
        refusals.append("R05 HEAD or the tree changed while the command ran:\n"
                        + after["status"].decode("utf-8", "replace"))
    if status or failed:
        refusals.append(f"R02 the run failed (exit {status}; failed cases {failed})")
    if not executed:
        refusals.append("R03 zero cases executed; a selection that runs nothing proves nothing")
    if total is None or total != len(verdicts):
        refusals.append(f"R07 the runner reports {len(verdicts)} named cases for a total of {total}")
    if missing := sorted(set(required) - set(executed)):
        refusals.append(f"R04 required cases did not execute and pass: {missing}")
    if refusals:
        kept = root / EVIDENCE_DIRECTORY / "refused" / f"{evidence_id}.log"
        kept.parent.mkdir(parents=True, exist_ok=True)
        kept.write_bytes(log)
        raise Refused("\n".join(refusals) + f"\nlog: {kept.relative_to(root)}")
    source = {"head": before["revision"].decode().strip(),
              "dirty_digest": hashlib.sha256(before["patch"]).hexdigest()}
    run = {"platform": f"native-{platform.system()} {platform.machine()}", "passed": True,
           "files_changed_during_run": [], "scope": scope, "argv": list(argv),
           "environment_names": sorted(environment), "exit": status, "seconds": seconds,
           "executed_count": len(executed), "failed_count": 0, "skipped_count": skipped,
           "log_sha256": hashlib.sha256(log).hexdigest()}
    directory.mkdir(parents=True)
    (directory / "log.txt").write_bytes(log)
    for name, data in reports.items():
        (directory / name).write_bytes(data)
    receipt = directory / "receipt.json"
    _write_json(receipt, {"id": evidence_id, "source": source, **run, "executed": executed,
                          "reports_sha256": {name: hashlib.sha256(data).hexdigest()
                                             for name, data in reports.items()}})
    entry = {"id": evidence_id, "receipt": (EVIDENCE_DIRECTORY / evidence_id / "receipt.json").as_posix(),
             "receipt_sha256": hashlib.sha256(receipt.read_bytes()).hexdigest(), "source": source,
             **run, "historical": False}
    entry["entry_sha256"] = entry_digest(entry)
    part = _part_files(root, "evidence_registry")[-1]
    _write_json(part, json.loads(part.read_text(encoding="utf-8")) + [entry])
    return entry


def _test_body(lines: list[str], start: int, path: str) -> range:
    """1-based line numbers of the test definition at ``start`` through its end."""
    if path.endswith(".py"):
        indent = len(lines[start - 1]) - len(lines[start - 1].lstrip())
        end = start
        while end < len(lines) and (not lines[end].strip()
                                     or len(lines[end]) - len(lines[end].lstrip()) > indent):
            end += 1
        return range(start, end + 1)
    depth, opened = 0, False
    for number in range(start, len(lines) + 1):
        depth += lines[number - 1].count("{") - lines[number - 1].count("}")
        opened = opened or "{" in lines[number - 1]
        if opened and depth <= 0:
            return range(start, number + 1)
    return range(start, len(lines) + 1)


def bind_test(root: Path, binding_id: str, name: str, source: str, evidence_id: str, case: str,
              package: str, target: str, covers: str, oracles: list[int], negative_control: bool,
              review: str, limitation: str | None = None) -> dict:
    """Append a clause binding computed from the tree and refuse unless the ledger validates."""
    data = _load(root)
    if any(binding["id"] == binding_id for binding in data["bindings"]):
        raise Refused(f"L13 binding {binding_id} already exists; choose a new id")
    evidence = next((e for e in data["evidence_registry"] if e["id"] == evidence_id), None)
    if evidence is None:
        raise Refused(f"L02 evidence {evidence_id} is not registered; record it first")
    receipt = root / evidence.get("receipt", "")
    if not receipt.is_file() or case not in json.loads(receipt.read_text(encoding="utf-8")).get("executed", []):
        raise Refused(f"L05 {case} is not in the executed cases of {evidence_id}'s receipt on this machine")
    file = root / source
    lines = file.read_text(encoding="utf-8").splitlines()
    regex = re.compile(DEFINITION.format(name=re.escape(name)))
    starts = [number for number, line in enumerate(lines, 1) if regex.search(line)]
    if len(starts) != 1:
        raise Refused(f"L03 {source} defines {name} {len(starts)} times; bind exactly one definition")
    anchors = _assertion_anchors(lines, source, name)
    asserts = [anchor["line"] for anchor in anchors]
    if not asserts:
        raise Refused(f"L04 {name} in {source} has no assertion line to cite")
    binding = {
        "name": name,
        "source_locations": [{"path": source, "function": name,
                              "file_sha256": hashlib.sha256(file.read_bytes()).hexdigest()}],
        "assertion_locations": [{"path": source, **{key: value for key, value in anchor.items() if key not in ("line", "end_line")}}
                                for anchor in anchors],
        "execution_witnesses": [{
            "evidence": evidence_id, "case": case, "package": package, "target": target,
            "result": "passed", "skipped": False, "source_head": evidence["source"]["head"],
            "historical": bool(evidence.get("historical")), "log_sha256": evidence["log_sha256"]}],
        "relation": CLAUSE_RELATION,
        "covers": {covers: {"oracles": sorted(oracles), "negative_control": negative_control}},
        "review": review, "limitation": limitation, "id": binding_id,
    }
    groups = [(path, json.loads(path.read_text(encoding="utf-8"))) for path in _part_files(root, "groups")]
    owner = next(((path, value, row) for path, value in groups for group in value
                  for row in group["cases"] if row["id"] == covers), None)
    if owner is None:
        raise Refused(f"L02 case {covers} is not in the ledger")
    if not set(oracles) <= set(range(len(owner[2]["oracles"]))):
        raise Refused(f"L07 {covers} has oracles 0..{len(owner[2]['oracles']) - 1}, not {oracles}")
    if binding_id not in owner[2]["binding_ids"]:
        owner[2]["binding_ids"].append(binding_id)
    data["bindings"].append(binding)
    data["groups"] = [group for _path, value in groups for group in value]
    errors = ledger_errors(data, root, committed_registry(root))
    if errors:
        raise Refused("the ledger would not validate with this binding:\n" + "\n".join(errors))
    catalog_path = root / LEDGER / "catalog.json"
    catalog = json.loads(catalog_path.read_text(encoding="utf-8"))
    part = [p for p in catalog["parts"] if p["key"] == "bindings"][-1]
    if "range" in part:
        part["range"][1] += 1
        _write_json(catalog_path, catalog)
    part_path = root / LEDGER / part["file"]
    _write_json(part_path, json.loads(part_path.read_text(encoding="utf-8")) + [binding])
    _write_json(owner[0], owner[1])
    return binding


FIX = "python3 scripts/ci/check_session_acceptance.py --fix"
DRIFT = re.compile(r"^L0[34] (?P<binding>\S+) (?P<path>[^\s:]+):(?P<line>\d+) is not ")


def _part_holding(root: Path, key: str, identity: str) -> str:
    """The ledger part file that holds row ``identity`` of ``key``, for a message."""
    for path in _part_files(root, key):
        try:
            rows = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            continue
        if key == "groups":
            if any(row["id"] == identity or any(case["id"] == identity for case in row["cases"])
                   for row in rows):
                return path.relative_to(root).as_posix()
        elif any(row.get("id") == identity for row in rows):
            return path.relative_to(root).as_posix()
    return (LEDGER / "catalog.json").as_posix()


def remedy(error: str, root: Path = ROOT) -> str:
    """The one next step for a refusal: a command, or the decision and where to record it."""
    code, _, rest = error.partition(" ")
    subject = rest.split(" ", 1)[0]
    try:
        if DRIFT.match(error):
            return f"the test moved within its file; run `{FIX}` to re-point {subject} at it"
        if code == "L03":
            if "does not uniquely define" in error:
                return "select an unambiguous function and bind its executed case again; changing a line number cannot restore its identity"
            name = error.rsplit(" ", 1)[-1]
            return (f"{name} is gone from that file. Decide: renamed -> set {subject}.name and run `{FIX}` "
                    "(its evidence still names the old case; record and bind again if the body changed); "
                    f"moved to another file -> change {subject}.source_locations/assertion_locations paths "
                    f"and run `{FIX}`; deleted -> bind the case to a test that proves it "
                    f"(`check_session_acceptance.py bind ...`). `git log -S '{name}' --oneline` finds the change. "
                    f"Edit {_part_holding(root, 'bindings', subject)}")
        if code == "L02" and " source " in error:
            return (f"the cited file moved or was deleted; `git log --follow --name-status -- <old path>` "
                    f"finds it. Update {subject}'s paths in {_part_holding(root, 'bindings', subject)}, "
                    f"then run `{FIX}`")
        if code == "L02" and " entrypoint " in error:
            return f"point {subject}.entrypoint at the group's current owner file in {_part_holding(root, 'groups', subject)}"
        if code == "L02":
            return "record the evidence first (`check_session_acceptance.py record ...`) or bind an existing id"
        if code == "L04":
            if "does not uniquely contain" in error:
                return "review the missing, changed or duplicated assertion and record/bind a fresh execution; line-number repair cannot validate it"
            return (f"cite an assertion line of {subject}'s test body in "
                    f"{_part_holding(root, 'bindings', subject)}, or bind it again with `check_session_acceptance.py bind`")
        if code == "L11":
            return (f"evidence entries are immutable: restore {subject} from `git show HEAD:{LEDGER.as_posix()}/<registry part>`; "
                    "new evidence needs a new id from `check_session_acceptance.py record`")
        if code == "L01":
            return (f"if the case state change is intended, write the counts the cases produce into "
                    f"{(LEDGER / 'catalog.json').as_posix()} counts; otherwise restore the case state")
        if code in ("L05", "L06"):
            return ("re-record a passing run with `check_session_acceptance.py record ...` and rebind with "
                    "`check_session_acceptance.py bind ...`; a witness is never edited by hand")
        if code in ("L07", "L08", "L09", "L10", "L12", "L14"):
            return (f"decide the case's evidence state in {_part_holding(root, 'groups', subject)}: bind what it "
                    "still lacks, or record the reason the decision table asks for")
        if code == "L13":
            return "give the duplicated row a new id"
        if code == "L15":
            return "use the catalog's symbols-v1 function/statement and assertion digests; line-number repair cannot establish proof identity"
    except (OSError, ValueError, KeyError):
        pass
    return "see the decision table in scripts/ci/check_session_acceptance.py"


def report(errors: list[str], root: Path = ROOT) -> str:
    """Every refusal with its next step, then the one command when some are mechanical."""
    lines = [f"session-acceptance: {error}\n  next: {remedy(error, root)}" for error in errors]
    fixable = sum(bool(DRIFT.match(error)) for error in errors)
    if fixable:
        lines.append(f"session-acceptance: {fixable} of {len(errors)} refusal(s) are line drift; "
                     f"run `{FIX}`, review the diff, and stage {LEDGER.as_posix()}/")
    return "\n".join(lines)


def _head_lines(root: Path, path: str) -> list[str] | None:
    import formal_sources

    try:
        if not formal_sources.git_output(root, "ls-tree", "--name-only", "HEAD", "--", path).strip():
            return None
        return formal_sources.git_output(root, "show", f"HEAD:{path}").decode("utf-8").splitlines()
    except (OSError, ValueError, subprocess.CalledProcessError, formal_sources.SourceError):
        return None


def _relocated_assertions(binding: dict, path: str, lines: list[str], start: int,
                          head: list[str] | None) -> tuple[list[int], str]:
    """Each cited assertion where the same line moved since HEAD, else every body assertion.

    A cited line may sit in a helper the test calls, outside its body, so the
    move is read from a line diff of the whole file against HEAD; an edited
    line is found by its unchanged text nearest to where it would be.
    """
    body = [number for number in _test_body(lines, start, path) if ASSERTION.search(lines[number - 1])]
    old_start = next((location["line"] for location in binding["source_locations"]
                      if location["path"] == path), 0)
    sites = [site for site in binding.get("assertion_locations", []) if site["path"] == path]
    if head and 0 < old_start <= len(head) and binding["name"] in head[old_start - 1]:
        unchanged: dict[int, int] = {}
        matcher = difflib.SequenceMatcher(None, head, lines, autojunk=False)
        for tag, old, old_end, new, _new_end in matcher.get_opcodes():
            if tag == "equal":
                unchanged.update({old + offset + 1: new + offset + 1 for offset in range(old_end - old)})
        mapped = []
        for site in sites:
            line = site.get("line", 0)
            text = head[line - 1].strip() if 0 < line <= len(head) else ""
            if not ASSERTION.search(text):
                # HEAD already cited a non-assertion: a choice, not a move.
                raise Refused(f"X03 {binding['id']}: {path}:{line} was not an assertion at HEAD either; "
                              "choose the assertion lines by hand")
            if line in unchanged:
                mapped.append(unchanged[line])
                continue
            matches = [number for number, current in enumerate(lines, 1) if current.strip() == text]
            if not matches:
                break
            expected = start + (line - old_start)
            mapped.append(min(matches, key=lambda number: (abs(number - expected), number)))
        else:
            return mapped, "same assertion lines"
    return body, "every assertion of the body, as `bind` derives them"


def relocate_bindings(root: Path = ROOT) -> tuple[list[str], list[str]]:
    """Re-point bindings whose test moved within its file; write only line numbers.

    Returns (what moved, what was refused). A refusal leaves its binding as it was.
    """
    moved, refused = [], []
    cache: dict = {}
    data = _load(root)
    by_id = {binding["id"]: binding for binding in data["bindings"]}
    stale = sorted({match["binding"] for error in ledger_errors(data, root)
                    if (match := DRIFT.match(error))})
    for identity in stale:
        binding = by_id[identity]
        updated, notes = copy.deepcopy(binding), []
        try:
            for location in updated["source_locations"]:
                path = location["path"]
                lines = _source_lines(root, path, cache)
                if lines is None:
                    continue
                regex = re.compile(DEFINITION.format(name=re.escape(binding["name"])))
                starts = [number for number, line in enumerate(lines, 1) if regex.search(line)]
                if len(starts) != 1:
                    raise Refused(f"X01 {identity}: {path} defines {binding['name']} {len(starts)} times; "
                                  "bind exactly one definition by hand")
                how = "definition only"
                if updated["relation"] == CLAUSE_RELATION:
                    assertions, how = _relocated_assertions(binding, path, lines, starts[0],
                                                            _head_lines(root, path))
                    if not assertions:
                        raise Refused(f"X02 {identity}: {binding['name']} in {path} has no assertion line to cite")
                    kept = [site for site in updated.get("assertion_locations", []) if site["path"] != path]
                    updated["assertion_locations"] = kept + [{"path": path, "line": number}
                                                             for number in assertions]
                notes.append(f"{identity} {binding['name']}: {path}:{location['line']} -> {starts[0]} ({how})")
                location["line"] = starts[0]
        except Refused as refusal:
            refused.append(str(refusal))
            continue
        by_id[identity] = updated
        moved += notes
    if not moved:
        return moved, refused
    for path in _part_files(root, "bindings"):
        rows = json.loads(path.read_text(encoding="utf-8"))
        rewritten = [by_id.get(row["id"], row) for row in rows]
        if rewritten != rows:
            _write_json(path, rewritten)
    return moved, refused


def fix(root: Path = ROOT) -> int:
    moved, refused = relocate_bindings(root)
    for line in moved:
        print(f"session-acceptance --fix: relocated {line}")
    for line in refused:
        print(f"session-acceptance --fix: refused {line}", file=sys.stderr)
    errors = ledger_errors(_load(root), root, committed_registry(root))
    if errors:
        print(report(errors, root), file=sys.stderr)
        return 1
    if moved:
        print(f"session-acceptance --fix: the ledger validates; review and stage {LEDGER.as_posix()}/")
    return 1 if refused else 0


def _subcommand(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(prog="check_session_acceptance.py", allow_abbrev=False)
    commands = parser.add_subparsers(dest="command", required=True)
    record = commands.add_parser("record", allow_abbrev=False,
                                 help="run a command and register its receipt")
    record.add_argument("--id", required=True)
    record.add_argument("--scope", required=True)
    record.add_argument("--require-case", action="append", default=[])
    record.add_argument("--env", action="append", default=[], metavar="NAME=VALUE")
    record.add_argument("command_argv", nargs=argparse.REMAINDER)
    bind = commands.add_parser("bind", allow_abbrev=False, help="bind an executed test to a case")
    for flag in ("--id", "--name", "--source", "--evidence", "--case", "--package", "--target",
                 "--covers", "--review"):
        bind.add_argument(flag, required=True)
    bind.add_argument("--oracle", type=int, action="append", default=[])
    bind.add_argument("--negative-control", action="store_true")
    bind.add_argument("--limitation")
    args = parser.parse_args(argv)
    try:
        if args.command == "record":
            command = args.command_argv[1:] if args.command_argv[:1] == ["--"] else args.command_argv
            if not command or any("=" not in item for item in args.env):
                parser.error("record needs -- ARGV and --env NAME=VALUE")
            entry = record_evidence(ROOT, args.id, args.scope, command, tuple(args.require_case),
                                    dict(item.split("=", 1) for item in args.env))
        else:
            entry = bind_test(ROOT, args.id, args.name, args.source, args.evidence, args.case,
                              args.package, args.target, args.covers, args.oracle,
                              args.negative_control, args.review, args.limitation)
    except Refused as refusal:
        print(f"session-acceptance {args.command}: refused\n{refusal}", file=sys.stderr)
        return 1
    print(json.dumps(entry, indent=2, ensure_ascii=False))
    return 0


def main(argv: list[str]) -> int:
    if argv == ["--self-test"]:
        return self_test()
    if argv == ["--fix"]:
        return fix(ROOT)
    if argv[:1] in (["record"], ["bind"]):
        return _subcommand(argv)
    if argv:
        print("usage: check_session_acceptance.py [--self-test | --fix | record ... | bind ...]", file=sys.stderr)
        return 2
    try:
        errors = ledger_errors(_load(ROOT), ROOT, committed_registry(ROOT))
    except HostRefused as refusal:
        print(refusal, file=sys.stderr)
        return 75
    if errors:
        print(report(errors, ROOT), file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
