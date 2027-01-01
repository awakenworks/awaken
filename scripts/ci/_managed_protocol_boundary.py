"""Semantic route and application boundaries for the Managed protocol adapter."""

import json
import re
import tempfile
from pathlib import Path

import _crate_boundary_workspace
import _execution_ownership_fitness


AWAKEN_MANAGED_EXTENSION_ROUTES = frozenset(
    {
        ("GET", "/v1/awaken/environments/default"),
        ("PUT", "/v1/awaken/environments/default"),
        ("GET", "/v1/awaken/files/{}/preview"),
        ("GET", "/v1/awaken/memory-stores/{}/dream-policy"),
        ("GET", "/v1/awaken/repositories"),
        ("POST", "/v1/awaken/repositories"),
        ("GET", "/v1/awaken/repositories/{}"),
        ("GET", "/v1/awaken/memory-stores/{}/copy-conflicts"),
        ("PUT", "/v1/awaken/memory-stores/{}/dream-policy"),
        ("GET", "/v1/awaken/sessions/{}/live-inbox"),
        ("GET", "/v1/awaken/sessions/{}/execution-evidence"),
        ("GET", "/v1/awaken/sessions/{}/execution-evidence/runs/{}"),
        ("GET", "/v1/awaken/sessions/{}/execution-evidence/timeline"),
        ("GET", "/v1/awaken/sessions/{}/content-capture"),
        ("GET", "/v1/awaken/sessions/{}/threads/{}/messages"),
        ("POST", "/v1/awaken/sessions"),
        ("POST", "/v1/awaken/sessions/{}/release"),
        ("POST", "/v1/awaken/sessions/{}/runs"),
        ("GET", "/v1/awaken/sessions/{}/runs/{}/events"),
        ("GET", "/v1/awaken/sessions/{}/runs/{}/dispatch"),
        ("POST", "/v1/awaken/sessions/{}/runs/{}/resume"),
        ("POST", "/v1/awaken/sessions/{}/runs/{}/resume/receipt"),
        ("POST", "/v1/awaken/sessions/{}/runs/{}/cancel"),
        ("POST", "/v1/awaken/sessions/{}/events/receipt"),
        ("POST", "/v1/awaken/sessions/{}/runs/{}/inputs"),
        ("POST", "/v1/awaken/sessions/{}/event-admissions/close"),
        ("POST", "/v1/awaken/sessions/{}/live-inbox"),
        ("PUT", "/v1/awaken/sessions/{}/live-inbox/order"),
        ("PUT", "/v1/awaken/sessions/{}/live-inbox/{}"),
        ("DELETE", "/v1/awaken/sessions/{}/live-inbox/{}"),
        ("PUT", "/v1/awaken/sessions/{}/resources"),
        ("GET", "/v1/awaken/sessions/{}/resources"),
        ("GET", "/v1/awaken/sessions/{}/usage-attribution"),
        ("POST", "/v1/awaken/sandbox-execution-policies"),
        ("POST", "/v1/awaken/sandbox-execution-policies/{}/versions"),
        ("GET", "/v1/awaken/sandbox-execution-policies/{}/versions/{}"),
        ("GET", "/v1/awaken/environments/{}/sandbox-execution-policy"),
        ("POST", "/v1/awaken/environments/{}/sandbox-execution-policy"),
        ("POST", "/v1/awaken/environments"),
    }
)

# Managed state reaching past the Session application to its raw collaborators
# (Runtime, repository, credential or Resource sources) is not checked here:
# the adapter holds only the application's role traits
# (crates/platform/session/awaken-session-application/src/roles.rs), which expose none of
# them, and the collaborators are crate-private to the application, so such a
# call does not compile.


# Construction sites are discovered from the production module graph, not
# enumerated per placement. The port declaration remains one authoritative API.
COORDINATOR_EXECUTION_PORTS = "crates/apps/awaken-coordinator/src/execution_ports.rs"


def session_admission_ownership_violations(sources: dict[str, str]) -> list[str]:
    """SessionApplication, never a protocol adapter, owns Run admission."""
    errors: list[str] = []
    for relative, source in sources.items():
        production = _crate_boundary_workspace.production_rust(source)
        for symbol in ("prepare_protocol_session", "ManagedSessionAdmission"):
            if re.search(rf"\b{symbol}\b", production):
                errors.append(
                    f"{relative}: obsolete protocol-owned Session admission {symbol!r}; "
                    "use SessionApplication's AdmitSessionRun command"
                )
    application = sources.get(
        "crates/platform/session/awaken-session-application/src/run_admission.rs", ""
    )
    required = (
        "pub async fn admit_session_run_for_owner",
        "pub struct SessionRunApplication",
        "impl Runs for SessionRunApplication",
        "run_admitted_session_for_owner",
    )
    if any(symbol not in application for symbol in required):
        errors.append(
            "awaken-session-application: missing the authoritative Session Run command or adapter"
        )
    # The composition root that builds the executor builds the one public Run
    # adapter over the Session application it injected, and the Coordinator
    # receives that adapter typed as SessionRunApplication, so every public Run
    # protocol it mounts admits through the application. The Managed adapter
    # holds only narrowed roles and is never the source of that application.
    ports = sources.get(COORDINATOR_EXECUTION_PORTS, "")
    execution_roots = {
        path: production
        for path, source in sources.items()
        if path != COORDINATOR_EXECUTION_PORTS
        for production in [_crate_boundary_workspace.production_rust(source)]
        if re.search(r"\bExecutionPorts\s*\{", production)
    }
    if not execution_roots or any(
        "SessionRunApplication::new(" not in production
        for production in execution_roots.values()
    ) or (
        not re.search(r"pub session_runs:\s*Arc<SessionRunApplication>", ports)
    ):
        errors.append(
            "awaken-coordinator: public Run protocols are not wired to SessionApplication admission"
        )
    coordinator = sources.get("crates/apps/awaken-coordinator/src/lib.rs", "")
    if "managed_state.session_application()" in _crate_boundary_workspace.production_rust(
        coordinator
    ):
        errors.append(
            "awaken-coordinator: the Session application is read back out of the Managed "
            "adapter; take it from the composition root"
        )
    return errors


def check_session_admission_ownership(repo_root: Path) -> list[str]:
    paths = _crate_boundary_workspace.production_module_files(
        _crate_boundary_workspace.crate_manifests(repo_root / "crates")
    )
    return session_admission_ownership_violations(
        {
            _crate_boundary_workspace.repository_path(path, repo_root): path.read_text(encoding="utf-8")
            for path in paths
        }
    )


def managed_route_inventory_violations(
    expected_core: set[tuple[str, str]],
    core: set[tuple[str, str]],
    extensions: set[tuple[str, str]],
) -> list[str]:
    errors: list[str] = []
    for route in sorted(core - expected_core):
        errors.append(f"non-Anthropic route in managed core: {route[0]} {route[1]}")
    for route in sorted(expected_core - core):
        errors.append(f"missing Anthropic managed route owner: {route[0]} {route[1]}")
    for route in sorted(extensions - AWAKEN_MANAGED_EXTENSION_ROUTES):
        errors.append(f"unlisted Awaken managed extension route: {route[0]} {route[1]}")
    for route in sorted(AWAKEN_MANAGED_EXTENSION_ROUTES - extensions):
        errors.append(f"missing listed Awaken managed extension route: {route[0]} {route[1]}")
    for method, path in sorted(extensions):
        if not path.startswith("/v1/awaken/"):
            errors.append(f"Awaken extension is not explicitly namespaced: {method} {path}")
    return errors


def official_managed_routes(repo_root: Path) -> set[tuple[str, str]]:
    manifest = json.loads(
        (
            repo_root
            / "contracts/anthropic-managed/upstream-oracle.generated.json"
        ).read_text(encoding="utf-8")
    )
    operations = (
        manifest["current"]["operations"]
        + [
            operation
            for anchor in manifest["anchors"]
            for operation in anchor["only_in_anchor"]
        ]
        + manifest["documented_routes"]
    )
    return {
        (operation["method"], operation["path"].replace("{*}", "{}"))
        for operation in operations
    }


def check_managed_route_inventory(repo_root: Path) -> list[str]:
    compatible_root = repo_root / "crates/platform/protocols/awaken-protocol-managed/src"
    # Awaken's /v1/awaken routes: the Managed-protocol extensions (in the
    # Managed adapter, speaking its envelope) and Awaken's own routes.
    extension_roots = (
        compatible_root / "awaken_extensions",
        repo_root / "crates/platform/protocols/awaken-protocol-awaken/src",
    )
    core: set[tuple[str, str]] = set()
    for path in sorted(compatible_root.glob("**/*.rs")):
        if extension_roots[0] not in path.parents:
            core.update(_execution_ownership_fitness._owned_routes(path))
    extensions: set[tuple[str, str]] = set()
    for root in extension_roots:
        for path in sorted(root.glob("**/*.rs")):
            extensions.update(_execution_ownership_fitness._owned_routes(path))
    normalized_core = {
        (method, route.replace("{*}", "{}")) for method, route in core
    }
    return managed_route_inventory_violations(
        official_managed_routes(repo_root), normalized_core, extensions
    )


def _rust_struct_fields(source: str, name: str) -> set[str]:
    declaration = re.search(rf"\bstruct\s+{name}\s*\{{([^}}]*)\}}", source, re.S)
    if declaration is None:
        return set()
    return set(
        re.findall(
            r"(?m)^\s*(?:pub(?:\([^)]*\))?\s+)?([A-Za-z_]\w*)\s*:",
            declaration.group(1),
        )
    )


def _rust_function_body_spans(source: str, names: set[str]) -> list[tuple[int, int]]:
    """Owned body ranges through the canonical offset-preserving Rust lexer."""
    syntax = _crate_boundary_workspace.rust_syntax(source)
    spans: list[tuple[int, int]] = []
    for function in re.finditer(r"\bfn\s+([A-Za-z_]\w*)\b", syntax):
        if function.group(1) not in names:
            continue
        end = _crate_boundary_workspace._rust_item_end(syntax, function.start())
        if end is None or syntax[end - 1] != "}":
            continue
        # Reuse the same item/balance owners as modularity. A header's const
        # expression may have braces, but only the function body closes the item.
        for brace in re.finditer(r"\{", syntax[function.end():end]):
            opening = function.end() + brace.start()
            if _crate_boundary_workspace._balanced_end(syntax, opening, "{", "}") == end:
                spans.append((opening, end))
                break
    return spans


def projection_input_boundary_violations(
    entrypoint: str,
    record: str,
    reducers: dict[str, str],
    adjacent_modules: dict[str, str] | None = None,
) -> list[str]:
    """Keep published SessionRecord content out of committed fact selection."""
    errors: list[str] = []
    test_only_modules = set(
        re.findall(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]\s*mod\s+(\w+)\s*;", entrypoint)
    )
    entrypoint = _crate_boundary_workspace.production_rust(entrypoint)
    record = _crate_boundary_workspace.production_rust(record)
    memo_fields = _rust_struct_fields(record, "ProjectionDeliveryMemo")
    allowed_memo = {
        "cache_revision", "transient_events", "transient_owners"
    }
    if memo_fields != allowed_memo:
        errors.append(
            "Managed projection warm memo must carry only cache CAS and transient preview fields"
        )
    if _rust_struct_fields(entrypoint, "CommittedPrefixBase") != {"owner_scope", "record", "memo"}:
        errors.append("Managed committed-prefix base must own root scope, fresh record and delivery memo")
    if not re.search(r"\bfn\s+into_delivery_memo\s*\(\s*self\s*\)", record):
        errors.append("SessionRecord must consume warm state through into_delivery_memo")
    if not re.search(r"let\s+Self\s*\{[^}]*\}\s*=\s*self", record, re.S):
        errors.append("warm-to-delivery-memo extraction must destructure every SessionRecord field")
    if not re.search(
        r"\bfn\s+build_committed_projection_candidate_over\s*\([^)]*base\s*:\s*CommittedPrefixBase",
        entrypoint,
        re.S,
    ):
        errors.append("the sole candidate reducer must accept CommittedPrefixBase, not a warm SessionRecord")
    for required in (
        "read_persisted_session_projection(session_id)",
        "rehydrated_session_for(",
        "SessionRecord::new(",
        ".into_delivery_memo()",
    ):
        if required not in entrypoint:
            errors.append(f"Managed projection lost its root-derived clean base: {required}")
    if re.search(r"\b(?:base_record|warm_record|published_record)\s*\.\s*(?:events|child_threads|checkpoint|permission_decisions)", entrypoint):
        errors.append("Managed candidate reads durable projection fields from its warm record")
    if re.search(r"\bself\.owner_scope\s*\(", entrypoint):
        errors.append("Managed candidate reads owner scope from its warm map, not the durable root")
    domain_call = "awaken_managed_session_events::derive_coordination_events("
    direct_count = entrypoint.count(domain_call)
    delegated_count = len(re.findall(r"\bevidence\s*\.\s*derive_plans\s*\(", entrypoint))
    evidence_sources = [
        _crate_boundary_workspace.production_rust(source)
        for relative, source in {**reducers, **(adjacent_modules or {})}.items()
        if relative.endswith("candidate_evidence.rs")
    ]
    bodies = [source[start:end] for source in evidence_sources
              for start, end in _rust_function_body_spans(source, {"derive_plans"})]
    direct_plan = direct_count == 1 and delegated_count == 0
    delegated_plan = (direct_count == 0 and delegated_count == 1 and len(bodies) == 1
                      and bodies[0].count(domain_call) == 1
                      and sum(source.count(domain_call) for source in evidence_sources) == 1)
    if not (direct_plan or delegated_plan):
        errors.append("Managed candidate lost its single committed-prefix domain plan")
    for relative, source in (adjacent_modules or {}).items():
        production = _crate_boundary_workspace.production_rust(source)
        if re.search(r"\b(?:issued_tool_events|coordination_orders|cross_posts)\s*\(", production):
            errors.append(
                f"{relative}: coordination fact selection must consume the committed-prefix plan"
            )
        # Child status lives in a sibling of committed_projection.rs. Discover
        # that sibling from the owning events directory below, rather than
        # keeping an allow/deny list of files that would miss a module split.
        for start, end in _rust_function_body_spans(
            production,
            {
                "plan_child_activity_projection",
                "append_child_disposition_projection",
                "append_parent_terminal_projection",
            },
        ):
            if re.search(r"\brecord\s*\.\s*child_threads\b", production[start:end]):
                errors.append(
                    f"{relative}: child fact selection reads rendered child Thread status"
                )
    for relative, source in reducers.items():
        if Path(relative).stem in test_only_modules:
            continue
        production = _crate_boundary_workspace.production_rust(source)
        # CAS publication and prior-complete observation are delivery owners;
        # permit their bodies only. A second reducer in the same file cannot
        # inherit an exception just by sharing that file with the publisher.
        delivery_bodies = _rust_function_body_spans(
            production,
            {
                "publish_projection_candidate",
                "publish_projection_update",
                "refresh_committed_events_for_observation",
            },
        )
        for warm_read in re.finditer(r"\.\s*sessions\b", production):
            if not any(start <= warm_read.start() < end for start, end in delivery_bodies):
                errors.append(f"{relative}: committed reducer reads the warm Session cache")
        if re.search(r"\b(?:base_record|warm_record|published_record)\s*\.\s*(?:events|child_threads|checkpoint|permission_decisions)", production):
            errors.append(f"{relative}: committed reducer reads warm durable projection fields")
    return errors


def check_projection_input_boundary(repo_root: Path) -> list[str]:
    # The module declaration is the scope owner. Its same-stem directory is
    # walked in full, so a newly split reducer file enters the guard at once.
    module = (
        repo_root
        / "crates/platform/protocols/awaken-protocol-managed/src/state/events/committed_projection.rs"
    )
    record = module.parent.parent / "session_record.rs"
    reducer_paths = sorted(module.with_suffix("").rglob("*.rs"))
    adjacent_paths = sorted(module.parent.rglob("*.rs"))
    # One invocation observes every original path once, in first-read order.
    # Keep both inventories and their predicates; this is no cross-call cache.
    sources = {
        path: path.read_text(encoding="utf-8")
        for path in dict.fromkeys([*reducer_paths, *adjacent_paths, module, record])
    }
    reducers = {
        _crate_boundary_workspace.repository_path(path, repo_root): sources[path]
        for path in reducer_paths
    }
    adjacent_modules = {
        _crate_boundary_workspace.repository_path(path, repo_root): sources[path]
        for path in adjacent_paths
    }
    return projection_input_boundary_violations(
        sources[module],
        sources[record],
        reducers,
        adjacent_modules,
    )


def selftest() -> None:
    # Cause/effect graph and decision table:
    # C1 exact official compatible protocol-family inventory, C2 exact separately packaged and
    # namespaced extension inventory, C3 unknown core route, C4 unknown extension.
    # R1 C1+C2 -> accept; R2 C3 -> reject compatibility contamination;
    # R3 C4 -> reject implicit extension; R4 missing declared route -> reject drift.
    official = {("GET", "/v1/sessions"), ("POST", "/v1/sessions")}
    assert managed_route_inventory_violations(
        official, set(official), set(AWAKEN_MANAGED_EXTENSION_ROUTES)
    ) == [], "R1"
    assert managed_route_inventory_violations(
        official,
        set(official) | {("GET", "/v1/custom")},
        set(AWAKEN_MANAGED_EXTENSION_ROUTES),
    ), "R2"
    assert managed_route_inventory_violations(
        official,
        set(official),
        set(AWAKEN_MANAGED_EXTENSION_ROUTES) | {("GET", "/v1/custom")},
    ), "R3"
    assert managed_route_inventory_violations(official, set(), set()), "R4"

    # Independent literals prevent the production extension catalog from
    # self-proving: R5 repository list/create/read, R6 execution evidence,
    # and F1 Console input preview are Awaken-owned (R7 owns exact-Run control).
    # Each row has the same cause/effect rules: declared -> registered;
    # moved into compatible core -> contamination; omitted -> missing owner.
    # R6 cannot silently lose product evidence, and F1 is not an SDK download.
    for row, route in (
        ("R5 list", ("GET", "/v1/awaken/repositories")),
        ("R5 create", ("POST", "/v1/awaken/repositories")),
        ("R5 read", ("GET", "/v1/awaken/repositories/{}")),
        ("R6", ("GET", "/v1/awaken/sessions/{}/execution-evidence")),
        ("R6 run", ("GET", "/v1/awaken/sessions/{}/execution-evidence/runs/{}")),
        ("R6 timeline", ("GET", "/v1/awaken/sessions/{}/execution-evidence/timeline")),
        ("F1", ("GET", "/v1/awaken/files/{}/preview")),
    ):
        assert route in AWAKEN_MANAGED_EXTENSION_ROUTES, row + " registered"
        remaining = set(AWAKEN_MANAGED_EXTENSION_ROUTES) - {route}
        assert f"non-Anthropic route in managed core: {route[0]} {route[1]}" in (
            managed_route_inventory_violations(official, set(official) | {route}, remaining)
        ), row + " wrong owner"
        assert f"missing listed Awaken managed extension route: {route[0]} {route[1]}" in (
            managed_route_inventory_violations(official, set(official), remaining)
        ), row + " omitted"

    # R7 exact recovery/control stays on the declared Native extension owner.
    recovery_routes = {
        ("POST", "/v1/awaken/sessions/{}/runs/{}/resume/receipt"),
        ("POST", "/v1/awaken/sessions/{}/runs/{}/cancel"),
        ("POST", "/v1/awaken/sessions/{}/events/receipt"),
    }
    for route in recovery_routes:
        assert route in AWAKEN_MANAGED_EXTENSION_ROUTES, "R7 registered"
        remaining = set(AWAKEN_MANAGED_EXTENSION_ROUTES) - {route}
        assert f"missing listed Awaken managed extension route: {route[0]} {route[1]}" in (
            managed_route_inventory_violations(official, set(official), remaining)
        ), "R7 omitted"
        assert f"non-Anthropic route in managed core: {route[0]} {route[1]}" in (
            managed_route_inventory_violations(official, set(official) | {route}, remaining)
        ), "R7 wrong owner"
        replacement = ("GET", route[1])
        assert f"unlisted Awaken managed extension route: {replacement[0]} {replacement[1]}" in (
            managed_route_inventory_violations(official, set(official), remaining | {replacement})
        ), "R7 changed method"

    # Admission-ownership cause/effect graph: C8 SessionApplication owns the
    # neutral command and sole adapter; C9 the composition root builds that
    # adapter and the Coordinator receives it typed (A4 unbuilt, A6 erased);
    # C10 Managed or Coordinator defines a compatibility admission. Effects: E8 one owner;
    # E9 all public Run adapters share it; E10 reject a second creation/recovery
    # path. Decision table: A1 C8+C9,!C10 -> accept; A2 !C8 -> reject; A3 C10 ->
    # reject. The production stripper keeps test fixtures from becoming owners.
    # A2 retains the former execution-ownership admission refusal here: each of
    # the two entrypoints, the adapter declaration and its RunApplication impl is
    # independently necessary. Removing any one or several -> one canonical
    # structure error, never a second Host-fault report. Wiring/retired-path rules
    # remain distinct causes with their existing diagnostics and input scopes.
    valid = {
        "crates/platform/session/awaken-session-application/src/run_admission.rs":
            "pub async fn admit_session_run_for_owner() {} "
            "pub struct SessionRunApplication; "
            "impl Runs for SessionRunApplication {} "
            "fn run_admitted_session_for_owner() {}",
        "crates/apps/awaken-coordinator/src/lib.rs": "let session_runs = execution.session_runs;",
        **{f"crates/fixture-{placement}/src/lib.rs":
               "let runs = Arc::new(SessionRunApplication::new(runs, sessions)); "
               "let ports = ExecutionPorts { session_runs: runs };"
           for placement in ("local", "registered")},
        COORDINATOR_EXECUTION_PORTS: "pub session_runs: Arc<SessionRunApplication>,",
        "crates/platform/protocols/awaken-protocol-managed/src/state/sessions.rs": "",
    }
    assert session_admission_ownership_violations(valid) == [], "A1/E8/E9"
    missing = dict(valid)
    missing["crates/platform/session/awaken-session-application/src/run_admission.rs"] = ""
    structure_error = "awaken-session-application: missing the authoritative Session Run command or adapter"
    assert session_admission_ownership_violations(missing) == [structure_error], "A2 all absent"
    for marker in (
        "pub async fn admit_session_run_for_owner",
        "pub struct SessionRunApplication",
        "impl Runs for SessionRunApplication",
        "run_admitted_session_for_owner",
    ):
        missing_one = dict(valid)
        missing_one["crates/platform/session/awaken-session-application/src/run_admission.rs"] = (
            valid["crates/platform/session/awaken-session-application/src/run_admission.rs"].replace(marker, "", 1)
        )
        assert session_admission_ownership_violations(missing_one) == [structure_error], f"A2 {marker}"
    # A4 covers each production placement: neither may bypass the one Session
    # admission adapter after the co-located constructor moves into the CLI.
    for path, source in valid.items():
        if "let ports = ExecutionPorts" not in source:
            continue
        unwired = dict(valid)
        unwired[path] = source.replace("SessionRunApplication::new(", "OtherRuns::new(")
        assert session_admission_ownership_violations(unwired), f"A4/!E9 {path}"
    # A7 a new constructor in a newly nested production module is covered
    # without changing a scope list; A8 the same test-only module is not an
    # owner. Reuse Cargo/module discovery so the witness checks acquisition,
    # not just an already supplied dictionary. Missing all constructors must
    # also reject (A9), rather than pass vacuously.
    without_roots = {path: source for path, source in valid.items()
                     if "let ports = ExecutionPorts" not in source}
    assert session_admission_ownership_violations(without_roots), "A9 no constructors"
    with tempfile.TemporaryDirectory() as directory:
        repository = Path(directory)
        for relative, source in valid.items():
            target = repository / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(source, encoding="utf-8")
            _crate_boundary_workspace.ensure_fixture_manifest(target)
        application = repository / "crates/platform/session/awaken-session-application/src/lib.rs"
        application.write_text("mod run_admission;", encoding="utf-8")
        coordinator = repository / "crates/apps/awaken-coordinator/src/lib.rs"
        coordinator.write_text(coordinator.read_text() + "mod execution_ports;", encoding="utf-8")
        assert check_session_admission_ownership(repository) == [], "A7 existing constructors"
        extra = repository / "crates/fixture-new/src/nested/factory.rs"
        extra.parent.mkdir(parents=True, exist_ok=True)
        _crate_boundary_workspace.ensure_fixture_manifest(extra)
        entry = extra.parents[1] / "lib.rs"
        entry.write_text("mod nested;", encoding="utf-8")
        (extra.parent / "mod.rs").write_text("mod factory;", encoding="utf-8")
        extra.write_text("fn build() { let ports = ExecutionPorts { session_runs: bypass }; }", encoding="utf-8")
        assert check_session_admission_ownership(repository), "A7 new unadmitted constructor"
        entry.write_text("#[cfg(test)] mod nested;", encoding="utf-8")
        assert check_session_admission_ownership(repository) == [], "A8 test-only module"
    erased = dict(valid)
    erased[COORDINATOR_EXECUTION_PORTS] = "pub session_runs: Arc<dyn Runs>,"
    assert session_admission_ownership_violations(erased), "A6/!E9 erased port type"
    read_back = dict(valid)
    read_back["crates/apps/awaken-coordinator/src/lib.rs"] += (
        "; let sessions = managed_state.session_application();"
    )
    assert session_admission_ownership_violations(read_back), "A5/!E9"
    duplicate = dict(valid)
    duplicate["crates/platform/protocols/awaken-protocol-managed/src/state/sessions.rs"] = (
        "fn prepare_protocol_session() {}"
    )
    assert session_admission_ownership_violations(duplicate), "A3/E10"

    # Projection-input cause/effect table. C1 the reducer takes only a fresh
    # committed-prefix base and the warm memo has delivery fields; C2 a new
    # warm durable field or retired Session-update overlay enters that memo;
    # C3 a reducer reads the warm cache;
    # C4 a new split module is added below the owner directory; C5 an alias in
    # the publisher file reads the cache outside its CAS function; C6 the
    # candidate reads owner scope from a warm map. Effects: E1 C1 passes;
    # E2 C2/C3/C5/C6 fail; E3 C4 is scanned immediately. Rules:
    # P1=C1=>E1; P2=C1+C2=>E2; P3=C1+C3=>E2; P4=C1+C4+C3=>E3+E2;
    # P5=C1+C5=>E2 even though that file contains a legal publisher;
    # P6=C1+C6=>E2.
    # Constraint: within-pass `record` reads are legal only because the typed
    # CommittedPrefixBase is constructed from the durable Session root.
    entry = """
struct CommittedPrefixBase {
    owner_scope: String,
    record: SessionRecord,
    memo: ProjectionDeliveryMemo,
}
fn committed_prefix_base() {
    rehydrated_session_for(); SessionRecord::new();
}
fn build_committed_projection_candidate() {
    read_persisted_session_projection(session_id); record.into_delivery_memo();
}
fn build_committed_projection_candidate_over(base: CommittedPrefixBase) {}
fn plan() { awaken_managed_session_events::derive_coordination_events(); }
"""
    record = """
struct ProjectionDeliveryMemo {
    cache_revision: u64,
    transient_events: Vec<Event>,
    transient_owners: HashMap<String, String>,
}
fn into_delivery_memo(self) {
    let Self { cache_revision, events, checkpoint } = self;
}
"""
    assert projection_input_boundary_violations(entry, record, {}) == [], "P1/E1"
    for forbidden in ("durable_events: Vec<Event>", "overlay: ManagedLiveOverlay"):
        widened = record.replace(
            "    cache_revision: u64,",
            "    cache_revision: u64,\n    " + forbidden + ",",
        )
        assert projection_input_boundary_violations(entry, widened, {}), "P2/E2 " + forbidden
    raw = entry.replace("base: CommittedPrefixBase", "base: SessionRecord")
    assert projection_input_boundary_violations(raw, record, {}), "P3/E2 raw reducer"
    leak = {"future.rs": "fn reduce(&self) { self.sessions.lock().unwrap(); }"}
    assert projection_input_boundary_violations(entry, record, leak), "P3/E2 warm read"
    publisher = {
        "publisher.rs": "fn publish_projection_candidate(&self) { self.sessions.lock(); }"
    }
    assert projection_input_boundary_violations(entry, record, publisher) == [], "P1/E1 CAS owner"
    # Lexical ownership decision table: L1 ordinary escaped quotes and L2 raw
    # quotes/character braces are literals, not a premature end of the SAME
    # allowed publisher. L3 an adjacent real reducer still cannot borrow that
    # permission; L4 an unclosed body grants no permission. L5 a literal spelling
    # a function is not an owner. Reuse P1/P5's actual guard inputs/oracle, not a
    # parallel protocol classifier; offsets still index the original source.
    for row, literal in (
        ("L1", 'let text = "}\\\"{";'),
        ("L2 char", "let brace = '}';"),
        ("L2 raw", 'let text = r#""}""#;'),
    ):
        source = publisher["publisher.rs"].replace("{ self.sessions", "{ " + literal + " self.sessions")
        assert projection_input_boundary_violations(entry, record, {"publisher.rs": source}) == [], row
        assert _rust_function_body_spans(source, {"publish_projection_candidate"}) == [
            (source.index("{"), len(source))], row + " original offsets"
        assert projection_input_boundary_violations(entry, record, {"publisher.rs": source +
            " fn reduce(&self) { self.sessions.lock(); }"}), "L3 " + row
    assert projection_input_boundary_violations(entry, record, {"publisher.rs":
        "fn publish_projection_candidate(&self) { self.sessions.lock();"}), "L4 unclosed"
    assert _rust_function_body_spans('const DOC: &str = "fn publish_projection_candidate() {}";',
        {"publish_projection_candidate"}) == [], "L5 literal is not an owner"
    # L6 a bodyless trait declaration ends at its semicolon: it cannot grant
    # its delivery exception to the next reducer. L7 const-generic header braces
    # are not that function's body, either; only the canonical complete item
    # boundary can grant the original publisher body. The same real oracle must
    # still reject cache reads in headers and in an adjacent reducer.
    for row, header in (
        ("L6", "fn publish_projection_candidate(&self);"),
        ("L7 declaration", "fn publish_projection_candidate<const N: usize = { 1 }>(&self);"),
    ):
        source = "trait Publisher { " + header + " fn reduce(&self) { self.sessions.lock(); } }"
        assert projection_input_boundary_violations(entry, record, {"publisher.rs": source}), row
        assert _rust_function_body_spans(source, {"publish_projection_candidate"}) == [], row
    source = "fn publish_projection_candidate<const N: usize = { 1 }>(&self) { self.sessions.lock(); }"
    assert projection_input_boundary_violations(entry, record, {"publisher.rs": source}) == [], "L7 body"
    assert _rust_function_body_spans(source, {"publish_projection_candidate"}) == [
        (source.index("{ self.sessions"), len(source))], "L7 exact body offsets"
    assert projection_input_boundary_violations(entry, record, {"publisher.rs": source +
        " fn reduce(&self) { self.sessions.lock(); }"}), "L7 adjacent reducer"
    assert projection_input_boundary_violations(entry, record, {"publisher.rs":
        "fn publish_projection_candidate<const N: usize = { self.sessions.lock(); 1 }>(&self) {}"}), "L7 header is not body"
    alias_leak = {
        "publisher.rs": publisher["publisher.rs"]
        + " fn reduce(shared: &ManagedState) { let alias = &shared.sessions; alias.lock(); }"
    }
    assert projection_input_boundary_violations(entry, record, alias_leak), "P5/E2 alias"
    child_status_leak = {
        "lifecycle_projection.rs": "fn plan_child_activity_projection(record: &SessionRecord) { record.child_threads.iter(); }"
    }
    assert projection_input_boundary_violations(
        entry, record, {}, child_status_leak
    ), "P7/E2 child output read"
    child_wire_write = {
        "lifecycle_projection.rs": "fn append_delegation_projections(record: &mut SessionRecord) { record.child_threads.push(child); }"
    }
    assert projection_input_boundary_violations(
        entry, record, {}, child_wire_write
    ) == [], "P7/E1 output write"
    # Causes: P8 a sibling renderer feeds its emitted tool events back into
    # domain selection; P9 the candidate bypasses the single domain plan.
    # Effects: E2 each case is rejected. Decision rows R8=P8=>E2,
    # R9=P9=>E2; ordinary wire writes still satisfy P7/E1.
    rendered_feedback = {
        "timeline_encoding.rs": "fn issued_tool_events(record: &SessionRecord) { record.events.iter(); }"
    }
    assert projection_input_boundary_violations(
        entry, record, {}, rendered_feedback
    ), "P8/E2 rendered feedback"
    assert projection_input_boundary_violations(
        entry.replace("awaken_managed_session_events::derive_coordination_events()", "reuse_rendered_events()"),
        record, {},
    ), "P9/E2 missing domain plan"
    # C10 selection is delegated to the existing evidence owner; C11 that
    # owner is missing or selects twice; C12 direct and delegated paths coexist.
    # P10 C10 alone => pass; P11 C11/C12 => reject. The move keeps one selector
    # and cannot turn a helper name alone into proof of a committed-prefix plan.
    delegated_entry = entry.replace("awaken_managed_session_events::derive_coordination_events()", "evidence.derive_plans()")
    evidence_owner = {"candidate_evidence.rs": "fn derive_plans() { awaken_managed_session_events::derive_coordination_events(); }"}
    assert projection_input_boundary_violations(delegated_entry, record, evidence_owner) == [], "P10"
    assert projection_input_boundary_violations(delegated_entry, record, {}), "P11 missing owner"
    duplicate_owner = {"candidate_evidence.rs": evidence_owner["candidate_evidence.rs"].replace(
        "derive_coordination_events();", "derive_coordination_events(); awaken_managed_session_events::derive_coordination_events();")}
    assert projection_input_boundary_violations(delegated_entry, record, duplicate_owner), "P11 duplicate selector"
    assert projection_input_boundary_violations(entry + " fn extra() { evidence.derive_plans(); }", record, evidence_owner), "P11 parallel paths"
    assert projection_input_boundary_violations(
        entry + " fn late(&self) { self.owner_scope(session_id); }", record, {}
    ), "P6/E2 warm owner"
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        module = root / "crates/platform/protocols/awaken-protocol-managed/src/state/events/committed_projection.rs"
        module.parent.mkdir(parents=True)
        module.write_text(entry, encoding="utf-8")
        (module.parent.parent / "session_record.rs").write_text(record, encoding="utf-8")
        subtree = module.with_suffix("")
        subtree.mkdir()
        (subtree / "future.rs").write_text(leak["future.rs"], encoding="utf-8")
        assert check_projection_input_boundary(root), "P4/E3 newly split reducer included"
        # I1 reducer/adjacent/entry inventories overlap: each physical path is
        # read once in this invocation, with both original dictionaries/scopes.
        # I2 an equal-size/equal-mtime next invocation reads changed source afresh;
        # no mutable-source cache may replace the actual input observation.
        from unittest import mock
        import os
        reads: dict[Path, int] = {}
        original_read = Path.read_text
        def counted_read(path, *args, **kwargs):
            reads[path] = reads.get(path, 0) + 1
            return original_read(path, *args, **kwargs)
        with mock.patch.object(Path, "read_text", counted_read):
            assert check_projection_input_boundary(root), "I1 original warm-read refusal"
        assert set(reads) == {module, module.parent.parent / "session_record.rs", subtree / "future.rs"}, "I1 exact original inputs"
        assert all(count == 1 for count in reads.values()), ("I1 one fresh read", reads)
        future = subtree / "future.rs"
        original_stat = future.stat()
        old_text = future.read_text(encoding="utf-8")
        future.write_text("fn clean() {}".ljust(len(old_text)), encoding="utf-8")
        os.utime(future, ns=(original_stat.st_atime_ns, original_stat.st_mtime_ns))
        assert future.stat().st_size == original_stat.st_size
        assert future.stat().st_mtime_ns == original_stat.st_mtime_ns
        reads.clear()
        with mock.patch.object(Path, "read_text", counted_read):
            assert check_projection_input_boundary(root) == [], "I2 source changed despite equal size/mtime"
        assert all(count == 1 for count in reads.values()), "I2 one new observation per call"
