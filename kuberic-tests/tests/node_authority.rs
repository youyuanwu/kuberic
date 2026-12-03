use std::sync::Mutex;
use std::time::Duration;

use kube::{api::PostParams, Api, ResourceExt};
use kuberic_node::authority::{FmSession, LocalAuthority, Snapshot};
use kuberic_node::observer::{Authorization, NodeAuthority};
use kuberic_operator::{FrozenCohort, KubericSet, Teardown, TeardownStage};
use kuberic_tests::controller::{api::Kind, spec, Fixture, NAME, NAMESPACE};

struct LocalState {
    snapshot: Snapshot,
    grants: Vec<(FmSession, FmSession)>,
    fail_next: bool,
}

struct RecordingLocal(Mutex<LocalState>);

impl RecordingLocal {
    fn new(cohort: &FrozenCohort) -> Self {
        let config = cohort.fm_config().unwrap();
        Self(Mutex::new(LocalState {
            snapshot: Snapshot {
                node: config.nodes[0].identity.native().unwrap(),
                fm: FmSession {
                    source: config.fm.identity.native().unwrap(),
                    generation: config.generation().unwrap().number,
                },
            },
            grants: Vec::new(),
            fail_next: false,
        }))
    }

    fn grants(&self) -> Vec<(FmSession, FmSession)> {
        self.0.lock().unwrap().grants.clone()
    }
}

impl LocalAuthority for RecordingLocal {
    async fn snapshot(&self) -> Result<Snapshot, String> {
        Ok(self.0.lock().unwrap().snapshot.clone())
    }

    async fn authorize(&self, expected: FmSession, successor: FmSession) -> Result<(), String> {
        let mut state = self.0.lock().unwrap();
        state.grants.push((expected, successor));
        if std::mem::take(&mut state.fail_next) {
            return Err("injected lost authorization reply".into());
        }
        Ok(())
    }
}

async fn adapter(fixture: &Fixture) -> (NodeAuthority, RecordingLocal) {
    let cohort = fixture.set().await.status.unwrap().cohort().unwrap();
    let local = RecordingLocal::new(&cohort);
    let authority = NodeAuthority::new(
        fixture.client.clone(),
        cohort.clone(),
        &cohort.bindings[0].pod_uid,
    )
    .unwrap();
    (authority, local)
}

async fn write_status(fixture: &Fixture, set: &KubericSet) -> KubericSet {
    Api::<KubericSet>::namespaced(fixture.client.clone(), NAMESPACE)
        .replace_status(NAME, &PostParams::default(), set)
        .await
        .unwrap()
}

async fn successor(fixture: &Fixture) -> KubericSet {
    let mut set = fixture.set().await;
    let owner = &mut set
        .status
        .as_mut()
        .unwrap()
        .native_authority
        .as_mut()
        .unwrap()
        .owner;
    owner.holder_id = uuid::Uuid::new_v4().to_string();
    owner.instance += 4;
    owner.generation += 7;
    write_status(fixture, &set).await
}

#[tokio::test]
async fn exact_live_predecessor_and_committed_successor_grant_negotiation_not_admission() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let (mut authority, local) = adapter(&fixture).await;
    let original = local.snapshot().await.unwrap().fm;
    let before = fixture.set().await;
    let observed = authority.observe().await.unwrap();
    assert_eq!(
        authority.authorize(&observed, &local).await.unwrap(),
        Authorization::Current
    );
    assert!(local.grants().is_empty());
    assert_eq!(fixture.set().await, before);

    let committed = successor(&fixture).await;
    let owner = &committed
        .status
        .as_ref()
        .unwrap()
        .native_authority
        .as_ref()
        .unwrap()
        .owner;
    let mut expected = original.clone();
    expected.source.instance = owner.instance;
    expected.generation.generation = owner.generation;
    let observed = authority.observe().await.unwrap();
    for _ in 0..2 {
        assert_eq!(
            authority.authorize(&observed, &local).await.unwrap(),
            Authorization::Granted
        );
    }
    assert_eq!(
        local.grants(),
        vec![
            (original.clone(), expected.clone()),
            (original.clone(), expected.clone())
        ]
    );
    assert_eq!(local.snapshot().await.unwrap().fm, original);
    local.0.lock().unwrap().snapshot.fm = expected;
    assert_eq!(
        authority.authorize(&observed, &local).await.unwrap(),
        Authorization::Current
    );
    assert_eq!(local.grants().len(), 2);
    assert_eq!(fixture.set().await, committed);
    fixture.api.check();
}

#[tokio::test]
async fn queued_observation_cannot_authorize_after_owner_changes_and_regressions_block() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let (mut authority, local) = adapter(&fixture).await;
    let original = fixture.set().await;
    let stale = authority.observe().await.unwrap();
    let committed = successor(&fixture).await;
    let error = authority.authorize(&stale, &local).await.unwrap_err();
    assert!(
        error.to_string().contains("changed after observation"),
        "{error:#}"
    );
    assert!(local.grants().is_empty());
    let mut regressed = committed;
    regressed.status = original.status;
    write_status(&fixture, &regressed).await;
    let error = authority.observe().await.unwrap_err();
    assert!(error.to_string().contains("regressed"), "{error:#}");
    assert!(local.grants().is_empty());
    fixture.api.check();
}

#[tokio::test]
async fn api_failure_at_effect_boundary_never_uses_the_previous_observation_as_a_grant() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let (mut authority, local) = adapter(&fixture).await;
    let committed = successor(&fixture).await;
    let observed = authority.observe().await.unwrap();
    fixture.api.fail_next_read(Kind::Set);
    let error = authority.authorize(&observed, &local).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("injected read failure"),
        "{error:#}"
    );
    assert!(local.grants().is_empty());
    assert_eq!(
        authority.authorize(&observed, &local).await.unwrap(),
        Authorization::Granted
    );
    assert_eq!(fixture.set().await, committed);
    fixture.api.check();
}

#[tokio::test]
async fn same_name_recreated_parent_cannot_supply_authority_for_an_original_node() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let (mut authority, local) = adapter(&fixture).await;
    let original = fixture.set().await;
    let observed = authority.observe().await.unwrap();
    fixture
        .api
        .lose_object(NAMESPACE, Kind::Set, NAME, &original.uid().unwrap());
    let sets: Api<KubericSet> = Api::namespaced(fixture.client.clone(), NAMESPACE);
    let mut replacement = sets
        .create(
            &PostParams::default(),
            &KubericSet::new(NAME, spec("/opt/fube/package".into(), 8080)),
        )
        .await
        .unwrap();
    replacement.status = original.status;
    let uid = replacement.uid().unwrap();
    replacement
        .status
        .as_mut()
        .unwrap()
        .allocation
        .as_mut()
        .unwrap()
        .resource_uid = uid;
    write_status(&fixture, &replacement).await;
    let error = authority.authorize(&observed, &local).await.unwrap_err();
    assert!(
        error.to_string().contains("original parent UID"),
        "{error:#}"
    );
    assert!(local.grants().is_empty());
    fixture.api.check();
}

#[tokio::test]
async fn changed_bindings_schema_and_holder_reuse_cannot_authorize_a_successor() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let baseline = fixture.set().await.status.unwrap();
    for fault in 0..6 {
        let (mut authority, local) = adapter(&fixture).await;
        let observed = authority.observe().await.unwrap();
        let mut set = successor(&fixture).await;
        let status = set.status.as_mut().unwrap();
        match fault {
            0 => status.bindings.as_mut().unwrap()[0].pod_uid = "foreign-pod".into(),
            1 => status.bindings.as_mut().unwrap()[0].ip = "127.0.0.9".into(),
            2 => status.allocation.as_mut().unwrap().fm.id = "abcd".into(),
            3 => status.native_authority.as_mut().unwrap().schema_version = 2,
            4 => {
                let owner = &mut status.native_authority.as_mut().unwrap().owner;
                let initial = &baseline.native_authority.as_ref().unwrap().owner;
                owner.instance = initial.instance;
                owner.generation = initial.generation;
            }
            5 => set.spec.image = "unsupported-upgrade:local".into(),
            _ => unreachable!(),
        }
        let changed = write_status(&fixture, &set).await;
        assert!(
            authority.authorize(&observed, &local).await.is_err(),
            "fault {fault}"
        );
        assert!(local.grants().is_empty(), "fault {fault}");
        let mut restore = changed;
        restore.status = Some(baseline.clone());
        write_status(&fixture, &restore).await;
    }
    fixture.api.check();
}

#[tokio::test]
async fn another_nodes_observation_and_unexplained_native_authority_are_rejected() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let (mut authority, local) = adapter(&fixture).await;
    successor(&fixture).await;
    let observed = authority.observe().await.unwrap();
    let baseline = local.snapshot().await.unwrap();
    for fault in 0..4 {
        let mut snapshot = baseline.clone();
        match fault {
            0 => snapshot.node.instance += 1,
            1 => snapshot.fm.source.instance += 100,
            2 => snapshot.fm.generation.generation += 100,
            3 => snapshot.fm.generation.owner = [99; 16],
            _ => unreachable!(),
        }
        local.0.lock().unwrap().snapshot = snapshot;
        assert!(
            authority.authorize(&observed, &local).await.is_err(),
            "fault {fault}"
        );
        assert!(local.grants().is_empty());
    }
    let cohort = fixture.set().await.status.unwrap().cohort().unwrap();
    let mut another = NodeAuthority::new(
        fixture.client.clone(),
        cohort.clone(),
        &cohort.bindings[1].pod_uid,
    )
    .unwrap();
    let foreign = another.observe().await.unwrap();
    local.0.lock().unwrap().snapshot = baseline;
    assert!(authority.authorize(&foreign, &local).await.is_err());
    assert!(local.grants().is_empty());
    fixture.api.check();
}

#[tokio::test]
async fn ambiguous_local_reply_freezes_the_exact_attempt_until_native_admission() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let (mut authority, local) = adapter(&fixture).await;
    successor(&fixture).await;
    let observed = authority.observe().await.unwrap();
    local.0.lock().unwrap().fail_next = true;
    let error = authority.authorize(&observed, &local).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("lost authorization reply"),
        "{error:#}"
    );
    assert_eq!(
        authority.authorize(&observed, &local).await.unwrap(),
        Authorization::Granted
    );
    let grants = local.grants();
    assert_eq!(grants[0], grants[1]);
    successor(&fixture).await;
    let next = authority.observe().await.unwrap();
    let error = authority.authorize(&next, &local).await.unwrap_err();
    assert!(
        error.to_string().contains("pending Node authorization"),
        "{error:#}"
    );
    assert_eq!(local.grants(), grants);
    local.0.lock().unwrap().snapshot.fm = grants[0].1.clone();
    assert_eq!(
        authority.authorize(&next, &local).await.unwrap(),
        Authorization::Granted
    );
    assert_eq!(local.grants()[2].0, grants[0].1);
    fixture.api.check();
}

#[tokio::test]
async fn bootstrap_cleanup_and_same_holder_generation_rounds_do_not_gain_authorization() {
    for fault in 0..3 {
        let fixture = Fixture::new().await;
        if fault == 0 {
            fixture.provision().await;
        } else {
            fixture.serving().await;
        }

        let (mut authority, local) = adapter(&fixture).await;
        authority.observe().await.unwrap();
        let mut set = if fault == 2 {
            fixture.set().await
        } else {
            successor(&fixture).await
        };
        let status = set.status.as_mut().unwrap();
        if fault == 1 {
            let cohort = status.cohort().unwrap();
            status.teardown = Some(Teardown {
                native_deleted: cohort
                    .allocation
                    .nodes
                    .iter()
                    .map(|node| node.node_id.clone())
                    .collect(),
                cleanup_confirmed: Default::default(),
                cohort,
                service_uid: "original-service".into(),
                started_unix_ms: 1000,
                deadline_unix_ms: 61000,
                stage: TeardownStage::Pods,
            });
        } else if fault == 2 {
            status.native_authority.as_mut().unwrap().owner.generation += 1;
        }
        write_status(&fixture, &set).await;
        let observed = authority.observe().await.unwrap();
        let error = authority.authorize(&observed, &local).await.unwrap_err();
        let expected = ["stable fully admitted", "cleanup-only", "same FM holder"][fault];
        assert!(error.to_string().contains(expected), "{error:#}");
        assert!(local.grants().is_empty());
        fixture.api.check();
    }
}

async fn wait_for(ready: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn scoped_watch_wakes_direct_validation_and_stale_events_cannot_rewind_a_grant() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let before = fixture.set().await;
    let cohort = before.status.as_ref().unwrap().cohort().unwrap();
    let local = RecordingLocal::new(&cohort);
    let mut authority = NodeAuthority::new(
        fixture.api.node_client(NAMESPACE, NAME),
        cohort.clone(),
        &cohort.bindings[0].pod_uid,
    )
    .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let observe = authority.run(
        &local,
        async { stopped.await.unwrap() },
        Duration::from_secs(30),
    );
    let scenario = async {
        wait_for(|| !fixture.api.watch_requests().is_empty()).await;
        assert!(local.grants().is_empty());
        let current = successor(&fixture).await;
        wait_for(|| !local.grants().is_empty()).await;
        let grants = local.grants();
        let owner = &current
            .status
            .as_ref()
            .unwrap()
            .native_authority
            .as_ref()
            .unwrap()
            .owner;
        assert_eq!(grants[0].1.source.instance, owner.instance);
        assert_eq!(grants[0].1.generation.generation, owner.generation);
        fixture
            .api
            .stale_watch(NAMESPACE, NAME, serde_json::to_value(before).unwrap());
        wait_for(|| local.grants().len() > grants.len()).await;
        assert!(local.grants().iter().all(|grant| grant == &grants[0]));
        assert!(fixture
            .api
            .watch_requests()
            .iter()
            .all(|selector| selector == &format!("metadata.name={NAME}")));
        assert_eq!(fixture.set().await, current);
        stop.send(()).unwrap();
    };
    let (observed, ()) = tokio::join!(observe, scenario);
    observed.unwrap();
    fixture.api.check();
}

#[tokio::test]
async fn api_outage_blocks_new_grants_and_watch_expiration_requeues_without_resetting_native_state()
{
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let (mut original, local) = adapter(&fixture).await;
    let scope = original.observe().await.unwrap();
    assert_eq!(
        original.authorize(&scope, &local).await.unwrap(),
        Authorization::Current
    );
    let cohort = fixture.set().await.status.unwrap().cohort().unwrap();
    let mut authority = NodeAuthority::new(
        fixture.api.node_client(NAMESPACE, NAME),
        cohort.clone(),
        &cohort.bindings[0].pod_uid,
    )
    .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let observe = authority.run(
        &local,
        async { stopped.await.unwrap() },
        Duration::from_millis(20),
    );
    let scenario = async {
        wait_for(|| !fixture.api.watch_requests().is_empty()).await;
        let watches = fixture.api.watch_requests().len();
        let mut next = fixture.set().await;
        let owner = &mut next
            .status
            .as_mut()
            .unwrap()
            .native_authority
            .as_mut()
            .unwrap()
            .owner;
        owner.holder_id = uuid::Uuid::new_v4().to_string();
        owner.instance += 1;
        owner.generation += 1;
        let before = local.snapshot().await.unwrap();
        fixture.api.set_read_failure(Some(503));
        write_status(&fixture, &next).await;
        wait_for(|| fixture.api.failed_reads() > 0).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(local.grants().is_empty());
        assert_eq!(local.snapshot().await.unwrap(), before);
        fixture.api.fail_next_watch(410);
        fixture.api.set_read_failure(None);
        wait_for(|| !local.grants().is_empty() && fixture.api.watch_requests().len() > watches)
            .await;
        assert_eq!(local.grants()[0].0, before.fm);
        assert_eq!(local.snapshot().await.unwrap(), before);
        stop.send(()).unwrap();
    };
    let (observed, ()) = tokio::join!(observe, scenario);
    observed.unwrap();
    fixture.api.check();
}
