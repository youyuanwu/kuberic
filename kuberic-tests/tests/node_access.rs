use k8s_openapi::api::rbac::v1::{Role, RoleBinding};
use kube::{api::PostParams, Api, ResourceExt};
use kuberic_operator::{access, ControllerPhase, Plan};
use kuberic_tests::controller::{api::Kind, Fixture, NAME, NAMESPACE};

#[tokio::test]
async fn pairs_get_exact_read_access_before_pods_and_pin_native_configuration() {
    let fixture = Fixture::new().await;
    let mut ready = false;
    for _ in 0..64 {
        let observation = fixture.controller.observe(NAME).await.unwrap();
        let plan = kuberic_operator::evaluate(&observation, &kuberic_tests::controller::settings());
        if matches!(plan, Plan::CreatePod(_)) {
            let access = observation.node_access;
            assert!(access.account.is_some() && access.role.is_some() && access.binding.is_some());
            ready = true;
            break;
        }
        fixture.controller.apply(&observation, plan).await.unwrap();
    }
    assert!(ready, "Node access was not provisioned before Pod creation");
    fixture.provision().await;
    let parent = fixture.set().await;
    let name = access::name(NAME);
    let role = Api::<Role>::namespaced(fixture.client.clone(), NAMESPACE)
        .get(&name)
        .await
        .unwrap();
    let rules = role.rules.unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].resource_names, Some(vec![NAME.into()]));
    assert_eq!(rules[0].resources, Some(vec!["kubericsets".into()]));
    assert_eq!(rules[0].verbs, vec!["get", "list", "watch"]);
    let binding = Api::<RoleBinding>::namespaced(fixture.client.clone(), NAMESPACE)
        .get(&name)
        .await
        .unwrap();
    assert_eq!(binding.role_ref.kind, "Role");
    assert_eq!(binding.role_ref.name, name);
    let subjects = binding.subjects.unwrap();
    assert_eq!(subjects.len(), 1);
    assert_eq!(subjects[0].name, name);
    assert_eq!(subjects[0].namespace.as_deref(), Some(NAMESPACE));
    for pod in fixture.pods().await {
        let spec = pod.spec.unwrap();
        assert_eq!(spec.service_account_name.as_deref(), Some(name.as_str()));
        assert_eq!(spec.automount_service_account_token, Some(false));
        let projection = spec
            .volumes
            .unwrap()
            .into_iter()
            .find_map(|volume| volume.projected)
            .unwrap();
        assert!(projection.sources.unwrap().iter().any(|source| source
            .service_account_token
            .as_ref()
            .is_some_and(|token| token.path == "token" && token.expiration_seconds == Some(3600))));
    }
    let cohort = parent.status.unwrap().cohort().unwrap();
    let mut config = kuberic_node::Config::for_cohort(&cohort, 0).unwrap();
    assert_eq!(
        config.authority.as_ref().unwrap().pod_uid,
        cohort.bindings[0].pod_uid
    );
    let mut wrong_lifetime = config.clone();
    wrong_lifetime.schema_version = kuberic_node::Lifetime::FixedNode as u32;
    assert!(wrong_lifetime
        .validate()
        .unwrap_err()
        .contains("authority configuration changed"));
    config.fm.identity.instance += 1;
    assert!(config
        .validate()
        .unwrap_err()
        .contains("authority configuration changed"));
    let mut config = kuberic_node::Config::for_cohort(&cohort, 0).unwrap();
    config.authority.as_mut().unwrap().pod_uid = cohort.bindings[1].pod_uid.clone();
    assert!(config.validate().is_err());
    fixture.api.check();
}

#[tokio::test]
async fn foreign_or_writable_node_roles_block_without_adoption_or_permission_repair() {
    for foreign in [false, true] {
        let fixture = Fixture::new().await;
        fixture.serving().await;
        let roles = Api::<Role>::namespaced(fixture.client.clone(), NAMESPACE);
        let name = access::name(NAME);
        let mut role = roles.get(&name).await.unwrap();
        if foreign {
            role.metadata.owner_references.as_mut().unwrap()[0].uid = "foreign-parent".into();
        } else {
            role.rules.as_mut().unwrap()[0].verbs.push("update".into());
        }
        let changed = roles
            .replace(&name, &PostParams::default(), &role)
            .await
            .unwrap();
        assert!(fixture
            .controller
            .reconcile(NAME)
            .await
            .unwrap()
            .blocked
            .is_some());
        assert_eq!(roles.get(&name).await.unwrap(), changed);
        assert_eq!(
            fixture.set().await.status.unwrap().phase,
            ControllerPhase::Blocked
        );
        fixture.api.check();
    }
}

#[tokio::test]
async fn owner_barrier_fences_a_queued_role_write_without_changing_permissions() {
    let fixture = Fixture::new().await;
    fixture.serving().await;
    let roles = Api::<Role>::namespaced(fixture.client.clone(), NAMESPACE);
    let name = access::name(NAME);
    let original = roles.get(&name).await.unwrap();
    let (arrived, resume) = fixture.api.pause_next_write(NAMESPACE, Kind::Role, &name);
    let old_api = roles.clone();
    let old_name = name.clone();
    let old_role = original.clone();
    let queued = tokio::spawn(async move {
        old_api
            .replace(&old_name, &PostParams::default(), &old_role)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(3), arrived)
        .await
        .unwrap()
        .unwrap();
    let (_, successor, _) = fixture.projection_successor().await;
    fixture.fence_successor(&successor).await;
    let fenced = roles.get(&name).await.unwrap();
    assert_eq!(fenced.rules, original.rules);
    assert_eq!(fenced.uid(), original.uid());
    assert_ne!(fenced.resource_version(), original.resource_version());
    resume.send(()).unwrap();
    assert!(
        matches!(queued.await.unwrap().unwrap_err(), kube::Error::Api(error) if error.code == 409)
    );
    assert_eq!(roles.get(&name).await.unwrap(), fenced);
    fixture.api.check();
}
