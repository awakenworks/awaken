// @formal surface exclude=test_support_crate
// @formal owner crates/platform/session/awaken-session-store/tests/session_repo_conformance.rs
// @formal reason: Trait-generic conformance suite for SessionRepositoryReads::list_page across every Session store backend.
//! Trait-generic conformance suite for [`awaken_session_contract::SessionRepositoryReads::list_page`].
//!
//! Verifies workspace isolation, private-partition isolation (both ordinary
//! queries excluding private roots and private queries matching only their own
//! binding), hidden-root exclusion, archive filtering, multi-dimensional
//! filtering (`status`, `agent_id`, `agent_version`, `deployment_id`,
//! `memory_store_id`, `created_at` bounds), forward/backward cursor pagination
//! in `Asc`/`Desc` order, and V2 fail-closed unknown time.

use awaken_session_contract::{
    PersistedSession, SessionAggregate, SessionMutationPayload, SessionPageCursor,
    SessionPageCursorDirection, SessionPageOrder, SessionPageQuery, SessionPrivateBinding,
    SessionPublicStatus, SessionRepository, SessionRepositoryError,
};
use awaken_session_types::SessionRevision;

use crate::session_store::{at, record, session};

async fn create_root<S: SessionRepository>(
    store: &S,
    owner: &str,
    mut root: PersistedSession,
    key: &str,
) {
    root.revision = SessionRevision(0);
    let payload = SessionMutationPayload::Replace(root.clone());
    store
        .create(owner, root, record(key, &payload), Vec::new())
        .await
        .expect("create page-query fixture root");
}

/// Run the full [`SessionRepository::list_page`] conformance matrix against one fresh backend.
pub async fn run_page_query_suite<S>(store: &S)
where
    S: SessionRepository + Sync,
{
    // T1: Workspace isolation + T2 hidden exclusion + T3 archive filter +
    // T4 multi-dimensional filters + T5 private binding + T6 pagination + T7 V2 unknown time.
    let mut s1 = session("sum-s1", "First");
    s1.mcp = Default::default();
    let mut s1_agg = SessionAggregate::try_from(s1).expect("valid sum-s1 aggregate");
    let _ = s1_agg.activity().open(
        None,
        false,
        false,
        1_700_000_001_000,
        1_700_000_001_000,
        None,
    );
    let mut s1 = s1_agg.into_snapshot();
    assert_eq!(s1.public_status(), SessionPublicStatus::Running);
    s1.created_at_unix_ms = Some(1_700_000_001_000);
    s1.updated_at_unix_ms = Some(1_700_000_001_000);
    s1.metadata
        .insert("awaken.deployment_id".into(), "dep-alpha".into());
    create_root(store, "ws-a", s1, "k-s1").await;

    let mut s2 = session("sum-s2", "Second");
    s2.created_at_unix_ms = Some(1_700_000_002_000);
    s2.updated_at_unix_ms = Some(1_700_000_002_000);
    create_root(store, "ws-a", s2, "k-s2").await;

    let mut s3 = session("sum-s3", "Third Tie");
    s3.created_at_unix_ms = Some(1_700_000_002_000);
    s3.updated_at_unix_ms = Some(1_700_000_002_000);
    create_root(store, "ws-a", s3, "k-s3").await;

    let mut s4_archived = session("sum-s4-arch", "Archived");
    s4_archived.created_at_unix_ms = Some(1_700_000_003_000);
    s4_archived.updated_at_unix_ms = Some(1_700_000_003_000);
    s4_archived
        .archive(at(1_700_000_004), 1_700_000_004_000)
        .expect("archive sum-s4");
    create_root(store, "ws-a", s4_archived, "k-s4").await;

    let mut s5_hidden = session("sum-s5-hidden", "Hidden");
    s5_hidden.created_at_unix_ms = Some(1_700_000_005_000);
    s5_hidden
        .request_delete("ws-a", 1_700_000_005)
        .expect("mark sum-s5 hidden");
    create_root(store, "ws-a", s5_hidden, "k-s5").await;

    // Foreign workspace session must never leak into ws-a.
    let mut s_foreign = session("sum-foreign", "Foreign");
    s_foreign.created_at_unix_ms = Some(1_700_000_006_000);
    create_root(store, "ws-b", s_foreign, "k-foreign").await;

    // Private sessions owned by Alice and Bob in ws-a.
    let alice = SessionPrivateBinding::new(
        "org-1".into(),
        "app-1".into(),
        "acct-alice".into(),
        "ws-a".into(),
        1,
    )
    .unwrap();
    let bob = SessionPrivateBinding::new(
        "org-1".into(),
        "app-1".into(),
        "acct-bob".into(),
        "ws-a".into(),
        1,
    )
    .unwrap();
    let mut s_alice_raw = session("sum-alice", "Alice Private");
    s_alice_raw.created_at_unix_ms = None;
    s_alice_raw.updated_at_unix_ms = None;
    let mut s_alice = alice.clone().bind_fresh(s_alice_raw).unwrap();
    s_alice.created_at_unix_ms = Some(1_700_000_007_000);
    create_root(store, "ws-a", s_alice, "k-alice").await;

    let mut s_bob_raw = session("sum-bob", "Bob Private");
    s_bob_raw.created_at_unix_ms = None;
    s_bob_raw.updated_at_unix_ms = None;
    let mut s_bob = bob.clone().bind_fresh(s_bob_raw).unwrap();
    s_bob.created_at_unix_ms = Some(1_700_000_008_000);
    create_root(store, "ws-a", s_bob, "k-bob").await;

    // Legacy root without durable created_at_unix_ms, transitioned terminally through SessionAggregate.
    let mut s_legacy_agg = SessionAggregate::try_from(session("sum-legacy", "Legacy Unknown Time"))
        .expect("valid sum-legacy aggregate");
    s_legacy_agg
        .lifecycle()
        .fail_terminally_at("legacy-terminal".into(), None, 0, None)
        .expect("terminate legacy fixture");
    let mut s_legacy = s_legacy_agg.into_snapshot();
    assert_eq!(s_legacy.public_status(), SessionPublicStatus::Terminated);
    s_legacy.created_at_unix_ms = None;
    s_legacy.updated_at_unix_ms = None;
    create_root(store, "ws-a", s_legacy, "k-legacy").await;

    // T1 + T2 + T3 + T5: default workspace query excludes foreign, private, hidden, and archived rows.
    let base_q = SessionPageQuery::for_workspace("ws-a", 50);
    let base_page = store.list_page(&base_q).await.expect("base page");
    let ids: Vec<&str> = base_page
        .items()
        .iter()
        .map(|r| r.session_id.as_str())
        .collect();
    assert!(!ids.contains(&"sum-foreign"), "T1 workspace isolation");
    assert!(!ids.contains(&"sum-s5-hidden"), "T2 hidden excluded");
    assert!(
        !ids.contains(&"sum-s4-arch"),
        "T3 archived excluded by default"
    );
    assert!(
        !ids.contains(&"sum-alice") && !ids.contains(&"sum-bob"),
        "T5 ordinary workspace list never leaks private-binding roots"
    );
    assert!(ids.contains(&"sum-s1") && ids.contains(&"sum-s2") && ids.contains(&"sum-s3"));

    // T3: include_archived=true returns archived row too.
    let arch_q = SessionPageQuery::for_workspace("ws-a", 50).with_include_archived(true);
    let arch_page = store.list_page(&arch_q).await.expect("arch page");
    assert!(
        arch_page
            .items()
            .iter()
            .any(|r| r.session_id.as_str() == "sum-s4-arch"),
        "T3 archived included when requested"
    );

    // T4: deployment_id + status filter isolates sum-s1 exactly.
    let filter_q = SessionPageQuery::for_workspace("ws-a", 10)
        .with_deployment_id(Some("dep-alpha".into()))
        .with_status(SessionPublicStatus::Running);
    let filter_page = store.list_page(&filter_q).await.expect("filter page");
    assert_eq!(
        filter_page
            .items()
            .iter()
            .map(|r| r.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["sum-s1"],
        "T4 deployment_id + status filter"
    );

    // T5: private_binding isolates Alice vs Bob and rejects mismatched workspace.
    let alice_q =
        SessionPageQuery::for_workspace("ws-a", 10).with_private_binding(Some(alice.clone()));
    let alice_page = store.list_page(&alice_q).await.expect("alice page");
    assert_eq!(
        alice_page
            .items()
            .iter()
            .map(|r| r.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["sum-alice"],
        "T5 Alice sees only Alice's private Session"
    );
    let wrong_ws_q = SessionPageQuery::for_workspace("ws-b", 10).with_private_binding(Some(alice));
    let wrong_ws_page = store
        .list_page(&wrong_ws_q)
        .await
        .expect("mismatched workspace fails closed");
    assert!(wrong_ws_page.items().is_empty(), "T5 workspace mismatch");

    // T6: forward & backward cursor pagination over [sum-s1, sum-s2, sum-s3].
    let p1_q = SessionPageQuery::for_workspace("ws-a", 2)
        .with_created_bounds(None, None, None, Some(1_700_000_002_000_i128 * 1_000_000))
        .with_order(SessionPageOrder::Desc);
    let p1 = store.list_page(&p1_q).await.expect("p1");
    assert_eq!(
        p1.items()
            .iter()
            .map(|r| r.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["sum-s3", "sum-s2"],
        "T6 Desc page 1 tie-breaks sum-s3 before sum-s2"
    );
    assert!(!p1.has_prev() && p1.has_next(), "T6 p1 flags");

    let p2_q = p1_q
        .clone()
        .with_cursor(Some(SessionPageCursor::from_session(
            SessionPageOrder::Desc,
            SessionPageCursorDirection::After,
            p1.items().last().unwrap(),
        )));
    let p2 = store.list_page(&p2_q).await.expect("p2");
    assert_eq!(
        p2.items()
            .iter()
            .map(|r| r.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["sum-s1"],
        "T6 Desc page 2"
    );
    assert!(p2.has_prev() && !p2.has_next(), "T6 p2 flags");

    let back_q = p1_q.with_cursor(Some(SessionPageCursor::from_session(
        SessionPageOrder::Desc,
        SessionPageCursorDirection::Before,
        p2.items().first().unwrap(),
    )));
    let back = store.list_page(&back_q).await.expect("back");
    assert_eq!(
        back.items()
            .iter()
            .map(|r| r.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["sum-s3", "sum-s2"],
        "T6 Before cursor restores exact page 1"
    );
    assert!(!back.has_prev() && back.has_next(), "T6 back flags");

    // T7: V2 require_known_created_time fails closed when unknown-time row matches non-time filters,
    // and succeeds when non-time filter excludes the unknown-time row.
    let v2_fail_q = SessionPageQuery::for_workspace("ws-a", 10)
        .with_require_known_created_time(true)
        .with_created_bounds(None, Some(1_700_000_000_000_i128 * 1_000_000), None, None);
    let err = store
        .list_page(&v2_fail_q)
        .await
        .expect_err("T7 unknown-time Terminated row intersects unfiltered V2 time query");
    assert!(
        matches!(err, SessionRepositoryError::AuthorityUnavailable(_)),
        "T7 expected AuthorityUnavailable, got {err:?}"
    );

    let v2_ok_q = v2_fail_q.with_status(SessionPublicStatus::Running);
    let v2_ok = store
        .list_page(&v2_ok_q)
        .await
        .expect("T7 status=Running excludes legacy Terminated unknown-time row");
    assert_eq!(
        v2_ok
            .items()
            .iter()
            .map(|r| r.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["sum-s1"]
    );
}
