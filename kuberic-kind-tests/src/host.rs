use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::OnceLock,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use kube::{CustomResourceExt, ResourceExt};
use serde_json::{json, Value};

use crate::{
    driver::Barrier, CatchupCut, ConfigurationCut, IdleCut, IdleRestart, PeerCut, Scenario,
};

mod progress;

#[derive(Clone, Debug)]
pub struct Cluster {
    name: String,
    context: String,
    kubeconfig: PathBuf,
}

fn withhold_pod_deletion(rules: &mut Value) -> Result<()> {
    for rule in rules.as_array_mut().context("operator rules")? {
        if rule["resources"]
            .as_array()
            .is_some_and(|resources| resources.iter().any(|r| r == "pods"))
        {
            rule["verbs"]
                .as_array_mut()
                .context("Pod verbs")?
                .retain(|v| v != "delete");
        }
    }
    Ok(())
}

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
}

fn target() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root().join("target"))
}

fn checked(command: &mut Command) -> Result<Output> {
    let output = command
        .output()
        .with_context(|| format!("starting {command:?}"))?;
    ensure!(
        output.status.success(),
        "{command:?} failed: {}\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

impl Cluster {
    pub fn requested() -> Result<Self> {
        let cluster = Self {
            name: std::env::var("KIND_CLUSTER_NAME").context("KIND_CLUSTER_NAME is required")?,
            context: std::env::var("KUBE_CONTEXT").context("KUBE_CONTEXT is required")?,
            kubeconfig: std::env::var("KUBECONFIG")
                .context("KUBECONFIG is required")?
                .into(),
        };
        cluster.validate()?;
        Ok(cluster)
    }

    fn validate(&self) -> Result<()> {
        let config = self
            .kubeconfig
            .to_str()
            .context("kubeconfig is not UTF-8")?;
        ensure!(
            self.name.starts_with("kuberic-")
                && self.name.len() <= 40
                && !self.name.ends_with('-')
                && self.name.bytes().all(|byte| byte.is_ascii_lowercase()
                    || byte.is_ascii_digit() || byte == b'-')
                && self.context == format!("kind-{}", self.name)
                && self.kubeconfig.is_absolute()
                && !config.contains([':', '\n', '\r'])
                && !self.kubeconfig.components().any(|component|
                    component == std::path::Component::ParentDir)
                && self.kubeconfig.file_name().is_some()
                && self.kubeconfig != Path::new(&std::env::var("HOME")?).join(".kube/config")
                && !self.kubeconfig.is_symlink(),
            "KinD tests require an isolated kuberic-* cluster, matching KUBE_CONTEXT and dedicated absolute KUBECONFIG"
        );
        Ok(())
    }

    fn receipt_path(&self) -> PathBuf {
        let mut path = self.kubeconfig.as_os_str().to_os_string();
        path.push(".kuberic-owner");
        path.into()
    }

    fn receipt(&self) -> String {
        format!(
            "cluster={}\ncontext={}\nkubeconfig={}\n",
            self.name,
            self.context,
            self.kubeconfig.display()
        )
    }

    pub fn from_env() -> Result<Self> {
        let cluster = Self::requested()?;
        ensure!(
            fs::read_to_string(cluster.receipt_path())
                .context("reading dedicated cluster ownership receipt")?
                == cluster.receipt(),
            "cluster ownership receipt does not match the requested cluster/context/kubeconfig"
        );
        ensure!(
            cluster.kubectl(&["config", "current-context"])?.trim() == cluster.context,
            "owned kubeconfig current context changed"
        );
        Ok(cluster)
    }

    fn kubectl_command(&self) -> Command {
        let mut command = Command::new("kubectl");
        command.arg("--kubeconfig").arg(&self.kubeconfig).args([
            "--context",
            &self.context,
            "--request-timeout=15s",
        ]);
        command
    }

    pub fn kubectl(&self, arguments: &[&str]) -> Result<String> {
        Ok(String::from_utf8(
            checked(self.kubectl_command().args(arguments))?.stdout,
        )?)
    }

    fn apply(&self, value: &Value) -> Result<()> {
        let mut command = self.kubectl_command();
        command
            .args([
                "apply",
                "--server-side",
                "--field-manager=kuberic-kind-tests",
                "-f",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        let mut child = command.spawn()?;
        let written = child
            .stdin
            .take()
            .context("kubectl stdin")?
            .write_all(&serde_json::to_vec(value)?);
        let status = child.wait()?;
        written?;
        ensure!(
            status.success(),
            "applying KinD test resources failed: {status}"
        );
        Ok(())
    }

    pub fn create(&self) -> Result<()> {
        ensure!(
            !self.kubeconfig.try_exists()? && !self.receipt_path().try_exists()?,
            "refusing to overwrite an existing kubeconfig or ownership receipt"
        );
        let clusters = checked(Command::new("kind").args(["get", "clusters"]))?;
        ensure!(
            !String::from_utf8(clusters.stdout)?
                .lines()
                .any(|name| name == self.name),
            "refusing to reuse an existing cluster"
        );
        fs::create_dir_all(self.kubeconfig.parent().context("kubeconfig parent")?)?;
        checked(
            Command::new("kind")
                .args([
                    "create",
                    "cluster",
                    "--name",
                    &self.name,
                    "--image",
                    "kindest/node:v1.34.0",
                    "--wait",
                    "120s",
                    "--config",
                ])
                .arg(root().join("kuberic-kind-tests/deploy/kind-config.yaml"))
                .arg("--kubeconfig")
                .arg(&self.kubeconfig),
        )?;
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.receipt_path())?
            .write_all(self.receipt().as_bytes())?;
        self.verify()
    }

    pub fn verify(&self) -> Result<()> {
        let current = Self::from_env()?;
        ensure!(
            current.name == self.name && current.kubeconfig == self.kubeconfig,
            "cluster environment changed"
        );
        self.kubectl(&["cluster-info"])?;
        Ok(())
    }

    pub fn delete(&self) -> Result<()> {
        let current = Self::from_env()?;
        ensure!(
            current.name == self.name && current.kubeconfig == self.kubeconfig,
            "cluster environment changed"
        );
        checked(Command::new("kind").args(["delete", "cluster", "--name", &self.name]))?;
        fs::remove_file(&self.kubeconfig)?;
        fs::remove_file(self.receipt_path())?;
        Ok(())
    }

    pub fn install(&self) -> Result<()> {
        self.verify()?;
        self.apply(&serde_json::to_value(kuberic_operator::KubericSet::crd())?)?;
        self.kubectl(&[
            "wait",
            "--for=condition=Established",
            "--timeout=60s",
            "crd/kubericsets.operator.kuberic.io",
        ])?;
        Ok(())
    }

    pub fn diagnostics(&self) -> Result<()> {
        let namespaces: Value = serde_json::from_str(&self.kubectl(&[
            "get",
            "namespaces",
            "-l",
            &format!("testing.kuberic.io/kind-owned={}", self.name),
            "-o",
            "json",
        ])?)?;
        let mut errors = Vec::new();
        for namespace in namespaces["items"].as_array().context("namespace list")? {
            let name = namespace["metadata"]["name"]
                .as_str()
                .context("namespace name")?;
            if let Err(error) = self.diagnose_namespace(name) {
                errors.push(format!("{error:#}"));
            }
        }
        ensure!(
            errors.is_empty(),
            "some diagnostics failed:\n{}",
            errors.join("\n")
        );
        Ok(())
    }

    fn diagnose_namespace(&self, name: &str) -> Result<()> {
        let mut errors = Vec::new();
        for arguments in [
            vec![
                "-n",
                name,
                "get",
                "jobs,pods,kubericsets,services",
                "-o",
                "yaml",
            ],
            vec![
                "-n",
                name,
                "get",
                "events",
                "--sort-by=.metadata.creationTimestamp",
            ],
        ] {
            match self.kubectl(&arguments) {
                Ok(output) => eprintln!("{output}"),
                Err(error) => errors.push(format!("{error:#}")),
            }
        }
        let pods: Value =
            serde_json::from_str(&self.kubectl(&["-n", name, "get", "pods", "-o", "json"])?)?;
        for pod in pods["items"].as_array().context("Pod list")? {
            let pod_name = pod["metadata"]["name"].as_str().context("Pod name")?;
            match self.kubectl(&[
                "-n",
                name,
                "logs",
                pod_name,
                "--all-containers=true",
                "--tail=-1",
            ]) {
                Ok(output) => eprintln!("{pod_name}:\n{output}"),
                Err(error) => errors.push(format!("{error:#}")),
            }
        }
        ensure!(
            errors.is_empty(),
            "some diagnostics failed:\n{}",
            errors.join("\n")
        );
        Ok(())
    }

    pub fn scenario(&self, scenario: Scenario) -> Result<()> {
        self.run_scenario(scenario, false)
    }
    pub fn logical_during_copy(&self) -> Result<()> {
        self.run_scenario(Scenario::LostBuildReplyFmRestart, true)
    }

    fn run_scenario(&self, scenario: Scenario, release_during_negotiation: bool) -> Result<()> {
        self.verify()?;
        static IMAGE: OnceLock<Result<String, String>> = OnceLock::new();
        let image = IMAGE
            .get_or_init(|| {
                scenario_image(std::env::var_os("KUBERIC_KIND_IMAGE"), || {
                    self.install()?;
                    prepare_image(self)
                })
                .map_err(|error| format!("{error:#}"))
            })
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let namespace = format!("kuberic-e2e-{}", uuid::Uuid::new_v4().simple());
        let resources = scenario_resources(&namespace, &self.name, image, scenario)?;
        let result = (|| {
            if scenario.holds_repair_commit() {
                self.hold_repair_commit(&namespace, scenario)?;
            }
            self.apply(&resources)?;
            self.wait_for_scenario(&namespace, scenario, release_during_negotiation)
        })();
        if scenario.holds_repair_commit() {
            for kind in [
                "validatingadmissionpolicybinding",
                "validatingadmissionpolicy",
            ] {
                self.kubectl(&["delete", kind, &namespace, "--ignore-not-found"])?;
            }
        }
        if let Err(error) = result {
            if let Err(diagnostics) = self.diagnose_namespace(&namespace) {
                eprintln!("Additional diagnostic failure: {diagnostics:#}");
            }
            bail!("{error:#}; failed namespace retained: {namespace}");
        }
        self.kubectl(&[
            "delete",
            "namespace",
            &namespace,
            "--wait=true",
            "--timeout=60s",
        ])?;
        Ok(())
    }

    fn hold_repair_commit(&self, namespace: &str, scenario: Scenario) -> Result<()> {
        // Reject only the first owner's selected write.
        let cut = if scenario.retirement_restart() == Some(IdleRestart::PendingRemoval) {
            "has(object.status.nativeAuthority.repair) && object.status.nativeAuthority.repair != null && has(object.status.nativeAuthority.repair.idleRemoved) && object.status.nativeAuthority.repair.idleRemoved == true"
        } else if scenario.retirement_restart() == Some(IdleRestart::PendingVacancy) {
            "has(object.status.failedReplacement) && object.status.failedReplacement != null && has(object.status.failedReplacement.vacated) && object.status.failedReplacement.vacated == true"
        } else if scenario.retirement_restart() == Some(IdleRestart::Reserved) {
            "has(object.status.bindings) && object.status.bindings != null && object.status.bindings.exists(b, b.pair.nodeInstance == 3)"
        } else if matches!(scenario, Scenario::ReservedReplacementFmRestart { .. }) {
            "has(object.status.bindings) && object.status.bindings != null && object.status.bindings.exists(b, b.pair.nodeInstance == 2)"
        } else if scenario == Scenario::PendingVoterVacancyFmRestart {
            "has(object.status.pairRetirement) && object.status.pairRetirement != null && object.status.pairRetirement.vacated == true"
        } else if scenario == Scenario::RedirectedPromotionFmRestart {
            "object.status.configurationEpoch == 12884901892 && size(object.status.nativeAuthority.members) == 2"
        } else if scenario == Scenario::PendingPromotionFmRestart {
            "object.status.configurationEpoch == 8589934595 && size(object.status.nativeAuthority.members) == 2"
        } else if scenario == Scenario::PendingRemovalFmRestart {
            "object.status.configurationEpoch == 4294967299 && size(object.status.nativeAuthority.members) == 2"
        } else if scenario.pending_launch() {
            "has(object.status.bindings) && object.status.bindings != null && object.status.bindings.exists(b, b.pair.nodeInstance == 3) && has(object.status.pairRetirement) && object.status.pairRetirement != null && !has(object.status.pairRetirement.launchPending)"
        } else if scenario.recovers_build() {
            "has(object.status.nativeAuthority.accepted) && object.status.nativeAuthority.accepted != null && object.status.nativeAuthority.accepted.kind == 'admitRepair'"
        } else if scenario.secondary_first() {
            "object.status.configurationEpoch == 4294967300"
        } else {
            "object.status.configurationEpoch == 8589934596"
        };
        let hold = match scenario {
            Scenario::BeforeLaunchFmRestart => Some(IdleRestart::Launch),
            Scenario::VoterFinalizerFmRestart => Some(IdleRestart::PodFinalizer),
            Scenario::VacatedVoterFmRestart => Some(IdleRestart::Vacated),
            _ => scenario.retirement_restart(),
        };
        let (rule, condition, expression) = match hold {
            Some(IdleRestart::Launch) => (
                json!({"apiGroups":[""],"apiVersions":["v1"],"operations":["UPDATE"],"resources":["configmaps"]}),
                format!("request.namespace == '{namespace}' && request.name.endsWith('-i2') && has(object.immutable) && object.immutable"),
                "object.metadata.annotations['operator.kuberic.io/writer-generation'] != '1'".to_string(),
            ),
            Some(IdleRestart::PodFinalizer) => (
                json!({"apiGroups":[""],"apiVersions":["v1"],"operations":["UPDATE"],"resources":["pods"]}),
                format!("request.namespace == '{namespace}' && has(oldObject.metadata.deletionTimestamp) && has(oldObject.metadata.annotations) && ('operator.kuberic.io/replaces' in oldObject.metadata.annotations) == {}", !scenario.voter_cleanup()),
                "object.metadata.annotations['operator.kuberic.io/writer-generation'] != '1' || (has(object.metadata.finalizers) && 'operator.kuberic.io/cleanup-report' in object.metadata.finalizers)".to_string(),
            ),
            Some(IdleRestart::ConfigMapDeletion) => (
                json!({"apiGroups":[""],"apiVersions":["v1"],"operations":["DELETE"],"resources":["configmaps"]}),
                format!("request.namespace == '{namespace}' && request.name.endsWith('-i2')"),
                "oldObject.metadata.annotations['operator.kuberic.io/writer-generation'] != '1'".to_string(),
            ),
            Some(IdleRestart::Vacated) => (
                json!({"apiGroups":[""],"apiVersions":["v1"],"operations":["CREATE"],"resources":["configmaps"]}),
                format!(
                    "request.namespace == '{namespace}' && object.metadata.name.endsWith('-i{}')",
                    if scenario.voter_cleanup() { 2 } else { 3 }
                ),
                "object.metadata.annotations['operator.kuberic.io/writer-generation'] != '1'"
                    .to_string(),
            ),
            _ => (json!({"apiGroups":["operator.kuberic.io"],"apiVersions":["v1alpha2"],"operations":["UPDATE"],"resources":["kubericsets/status"]}),
             format!("request.namespace == '{namespace}' && request.name == 'sample'"),
             format!("!(has(object.status.configurationEpoch) && object.status.nativeAuthority.owner.generation == 1 && {cut})")),
        };
        self.apply(&json!({
            "apiVersion":"admissionregistration.k8s.io/v1", "kind":"ValidatingAdmissionPolicy",
            "metadata":{"name":namespace},
            "spec":{
                "failurePolicy":"Fail",
                "matchConstraints":{"resourceRules":[rule]},
                "matchConditions":[{"name":"test-set","expression":condition}],
                "validations":[{
                    "expression":expression,
                    "message":"kuberic admission commit held"
                }]
            }
        }))?;
        self.apply(&json!({
            "apiVersion":"admissionregistration.k8s.io/v1","kind":"ValidatingAdmissionPolicyBinding",
            "metadata":{"name":namespace},
            "spec":{"policyName":namespace,"validationActions":["Deny"],
                "matchResources":{"namespaceSelector":{"matchLabels":{"kubernetes.io/metadata.name":namespace}}}}
        }))
    }

    fn verify_node_access(&self, namespace: &str, event: &Value, scenario: Scenario) -> Result<()> {
        let cohort: kuberic_operator::FrozenCohort =
            serde_json::from_value(event["cohort"].clone())?;
        cohort.fm_config()?;
        ensure!(
            cohort.allocation.namespace == namespace
                && event["set_uid"] == cohort.allocation.resource_uid,
            "Node access probe changed its original lifetime"
        );
        let encoded = serde_json::to_string(&cohort)?;
        for (index, node) in cohort.allocation.nodes.iter().enumerate() {
            let output = self.kubectl(&[
                "-n",
                namespace,
                "exec",
                &node.pod_name,
                "-c",
                "node",
                "--",
                "/opt/fube/kuberic-kind",
                "probe-node-authority",
                "--cohort",
                &encoded,
                "--node-index",
                &index.to_string(),
            ])?;
            let report: Value = serde_json::from_str(&output)?;
            ensure!(
                report["set_uid"] == cohort.allocation.resource_uid
                    && report["pod_uid"] == cohort.bindings[index].pod_uid
                    && report["node_id"] == node.node_id
                    && report["read_only"] == true
                    && report["scoped_list_watch"] == true,
                "Node credentials did not prove exact read-only API scope: {report}"
            );
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let logs =
                    self.kubectl(&["-n", namespace, "logs", &node.pod_name, "-c", "node"])?;
                let observed = logs
                    .lines()
                    .filter(|line| line.starts_with('{'))
                    .map(serde_json::from_str::<Value>)
                    .collect::<std::result::Result<Vec<_>, _>>()?
                    .iter()
                    .any(|event| {
                        event["event"] == "node_authority_observation"
                            && event["set_uid"] == cohort.allocation.resource_uid
                            && event["pod_uid"] == cohort.bindings[index].pod_uid
                            && event["message"] == "native session matches committed owner"
                    });
                if observed {
                    break;
                }
                ensure!(
                    Instant::now() < deadline,
                    "original Node did not directly observe its authority: {logs}"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
            eprintln!("{report}");
        }
        if scenario.unequal_progress() {
            self.hold_replication(namespace, &cohort)?;
        }
        self.apply(&json!({"apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {"name": "node-access-proven", "namespace": namespace},
            "data": {"setUid": cohort.allocation.resource_uid}}))
    }

    fn wait_for_scenario(
        &self,
        namespace: &str,
        scenario: Scenario,
        release_during_negotiation: bool,
    ) -> Result<()> {
        let application_fault = scenario.repairs_pair() || scenario == Scenario::Switchover;
        let deadline = Instant::now() + Duration::from_secs(600);
        let mut original_operator = None;
        let mut faults = BTreeMap::<u64, Value>::new();
        let mut restored = std::collections::BTreeSet::new();
        let mut copy_released = false;
        let mut held_promotion_reply = None;
        let mut election_retries = None;
        let mut idle_crashed = false;
        let mut role_released = false;
        let mut redirect_verified = false;
        let mut node_access_verified = false;
        let mut restart = None;
        let mut recovered = false;
        let unsent_removal = scenario.retirement_restart() == Some(IdleRestart::UnsentRemoval);
        let hold_successor_remove = scenario.unsent_add() && scenario.secondary_first();
        let fail_removal = matches!(
            scenario,
            Scenario::RetryIdle {
                cut: IdleCut::Ready,
                restart: IdleRestart::InDrop,
                ..
            }
        );
        loop {
            let job: Value = serde_json::from_str(
                &self.kubectl(&["-n", namespace, "get", "job", "driver", "-o", "json"])?,
            )?;
            ensure!(
                job["status"]["failed"].as_u64().unwrap_or(0) == 0,
                "in-cluster driver failed: {}",
                job["status"]
            );
            if application_fault || scenario == Scenario::NodeAuthority {
                let pods: Value = serde_json::from_str(&self.kubectl(&[
                    "-n",
                    namespace,
                    "get",
                    "pods",
                    "-l",
                    "job-name=driver",
                    "-o",
                    "json",
                ])?)?;
                if pods["items"]
                    .as_array()
                    .context("driver Pods")?
                    .iter()
                    .any(|pod| {
                        pod["status"]["containerStatuses"]
                            .as_array()
                            .is_some_and(|containers| {
                                containers
                                    .iter()
                                    .any(|container| container["state"]["running"].is_object())
                            })
                    })
                {
                    let logs = self.kubectl(&["-n", namespace, "logs", "job/driver"])?;
                    for line in logs.lines().filter(|line| line.starts_with('{')) {
                        let event: Value = serde_json::from_str(line)?;
                        if matches!(scenario, Scenario::RetryIdle { .. })
                            && event["event"] == "idle_bound"
                            && !idle_crashed
                        {
                            let cohort: kuberic_operator::FrozenCohort =
                                serde_json::from_value(event["cohort"].clone())?;
                            let victim = usize::from(!scenario.secondary_first());
                            let primary = 1 - victim;
                            let Scenario::RetryIdle { cut, .. } = scenario else {
                                unreachable!()
                            };
                            let copy = cut == IdleCut::Copy;
                            if copy {
                                let report =
                                    self.copy_barrier(namespace, &cohort, primary, false, false)?;
                                let target = cohort.fm_config()?.nodes[victim].replica_id;
                                // The provider marker may precede the Node's
                                // first snapshot of the matching remote build.
                                if report["held"] != true
                                    || !report["status"]["remote_builds"].as_array().is_some_and(
                                        |builds| builds.iter().any(|b| b["replica_id"] == target),
                                    )
                                {
                                    continue;
                                }
                                check_copy_build(&cohort, &report)?;
                                if scenario.copying_at_restart() {
                                    // The fault operator exits at the retirement commit.
                                    // Capture the survivors while A.2 is still connected.
                                    restart =
                                        Some(self.pair_processes(namespace, &cohort, 1, scenario)?);
                                }
                            } else if scenario.unsent_add() {
                                let status = self.inspect_survivor(namespace, &cohort, primary)?;
                                let idle = &cohort.bindings[victim].pair.replica;
                                if !status["remote_builds"].as_array().is_some_and(|builds| {
                                    builds.iter().any(|b| {
                                        b["replica_id"] == idle.replica_id
                                            && b["replica_instance"] == idle.replica_instance
                                            && b["ready"] == true
                                            && b["queued_replies"] == 1
                                    })
                                }) {
                                    continue;
                                }
                            } else {
                                let logs = self.kubectl(&[
                                    "-n",
                                    namespace,
                                    "logs",
                                    "deployment/kuberic-operator",
                                ])?;
                                if !logs
                                    .contains(&format!("holding repair Idle: {}", cut.argument()))
                                {
                                    continue;
                                }
                            }
                            if unsent_removal || fail_removal || hold_successor_remove {
                                self.repair_barrier(
                                    namespace,
                                    &cohort,
                                    primary,
                                    true,
                                    false,
                                    Barrier::IdleRemoval,
                                )?;
                            }
                            if scenario.retirement_restart() == Some(IdleRestart::Removed) {
                                let mut rules = json!(kuberic_operator::deploy::role_rules());
                                withhold_pod_deletion(&mut rules)?;
                                self.apply(&json!({
                                    "apiVersion":"rbac.authorization.k8s.io/v1", "kind":"Role",
                                    "metadata":{"namespace":namespace,"name":"kuberic-operator"},
                                    "rules": rules
                                }))?;
                            }
                            self.original_pod(namespace, &cohort, victim)?;
                            let crash: Value = serde_json::from_str(&self.kubectl(&[
                                "-n",
                                namespace,
                                "exec",
                                &cohort.allocation.nodes[victim].pod_name,
                                "-c",
                                "node",
                                "--",
                                "/opt/fube/kuberic-kind",
                                "crash-idle-host",
                                "--cohort",
                                &serde_json::to_string(&cohort)?,
                                "--node-index",
                                &victim.to_string(),
                            ])?)?;
                            ensure!(
                                crash["event"] == "idle_host_crashed"
                                    && crash["host_fault"] == true
                                    && crash["set_uid"] == cohort.allocation.resource_uid
                                    && crash["pod_uid"] == cohort.bindings[victim].pod_uid,
                                "missed the bound replacement: {crash}"
                            );
                            if copy {
                                let generation = if scenario.copying_at_restart() { 2 } else { 1 };
                                self.wait_copy_cancelled(namespace, &cohort, primary, generation)?;
                                if scenario.copying_at_restart() {
                                    ensure!(
                                        self.kubectl(&["-n", namespace, "logs", "deployment/kuberic-operator", "--previous"])?
                                            .contains("exiting after committed retirement before RemoveReplica"),
                                        "operator did not exit at the committed retirement"
                                    );
                                }
                            }
                            copy_released = true;
                            idle_crashed = true;
                        } else if event["event"] == "activation_bound" && !copy_released {
                            let (fresh, primary) =
                                scenario.held_copy_slots().context("unexpected held copy")?;
                            let cohort = serde_json::from_value(event["cohort"].clone())?;
                            let report = self.repair_barrier(
                                namespace,
                                &cohort,
                                primary,
                                false,
                                false,
                                Barrier::Activation,
                            )?;
                            if report["held"] != true {
                                continue;
                            }
                            check_copy_build(&cohort, &report)?;
                            let (target, barrier) = if let Some(cut) = scenario.lost_configuration()
                            {
                                (primary, Barrier::ConfigurationReplay(cut))
                            } else {
                                (fresh, Barrier::Activation)
                            };
                            self.repair_barrier(namespace, &cohort, target, true, false, barrier)?;
                            self.repair_barrier(
                                namespace,
                                &cohort,
                                primary,
                                false,
                                true,
                                Barrier::Activation,
                            )?;
                            copy_released = true;
                        } else if event["event"] == "activation_release_ready" && !role_released {
                            let (fresh, primary) = scenario
                                .activation_slots()
                                .context("unexpected activation release")?;
                            let cohort = serde_json::from_value(event["cohort"].clone())?;
                            ensure!(
                                restart.is_some()
                                    && original_operator.as_ref()
                                        == Some(&self.operator_uid(namespace, 1)?),
                                "activation release preceded operator restart"
                            );
                            let report = self.repair_barrier(
                                namespace,
                                &cohort,
                                primary,
                                false,
                                false,
                                Barrier::Activation,
                            )?;
                            let status = &report["status"];
                            ensure!(
                                status["local_configuration_stage"] == "Activate"
                                    && status["activation_acks"] == 1,
                                "Primary completed without replacement: {status}"
                            );
                            ensure!(
                                status["generations"]["send"] == 1
                                    && status["generations"]["receive"] == 1,
                                "Primary advanced generation before the replacement was ready: {status}"
                            );
                            if status["fm_connected"] != true {
                                continue;
                            }
                            let original = self.repair_barrier(
                                namespace,
                                &cohort,
                                fresh,
                                false,
                                false,
                                Barrier::Activation,
                            )?;
                            if original["status"]["delayed_activate"] != true
                                || original["status"]["activate_submissions"] == 1
                            {
                                continue;
                            }
                            self.repair_barrier(
                                namespace,
                                &cohort,
                                fresh,
                                false,
                                true,
                                Barrier::Activation,
                            )?;
                            role_released = true;
                        } else if scenario.restarts_fm()
                            && event["event"] == "restart_ready"
                            && restart.is_none()
                        {
                            let marker = if scenario.retirement_restart()
                                == Some(IdleRestart::BeforeRemove)
                            {
                                Some("holding committed retirement before RemoveReplica")
                            } else if scenario.bootstrap_cut().is_some() {
                                Some("holding fresh replacement")
                            } else if scenario.first_build() {
                                Some("holding first repair AddReplica before dispatch")
                            } else if scenario == Scenario::FirstPromotionFmRestart {
                                Some("holding first promotion before dispatch")
                            } else if scenario.holds_repair_commit() {
                                Some("kuberic admission commit held")
                            } else {
                                None
                            };
                            if let Some(marker) = marker {
                                if !self
                                    .kubectl(&[
                                        "-n",
                                        namespace,
                                        "logs",
                                        "deployment/kuberic-operator",
                                    ])?
                                    .contains(marker)
                                {
                                    continue;
                                }
                            }
                            let cohort: kuberic_operator::FrozenCohort =
                                serde_json::from_value(event["cohort"].clone())?;
                            if let Some(instance) = scenario.held_peer_instance() {
                                let [first, second] = Self::peer_order(&cohort, scenario)?;
                                if self.inspect_survivor(namespace, &cohort, second)?
                                    ["held_peer_instance"]
                                    != instance
                                    || self.inspect_survivor(namespace, &cohort, first)?
                                        ["peers_connected"]
                                        != 2
                                {
                                    continue;
                                }
                            }
                            if let Some((fresh, _)) = scenario.activation_slots() {
                                let report = self.repair_barrier(
                                    namespace,
                                    &cohort,
                                    fresh,
                                    false,
                                    false,
                                    Barrier::Activation,
                                )?;
                                if report["held"] != true
                                    || report["status"]["local_configuration_stage"] != "Secondary"
                                {
                                    continue;
                                }
                                ensure!(
                                    copy_released,
                                    "replacement missed Secondary activation: {report}"
                                );
                            }
                            if let Some(barrier) = scenario.promotion_barrier() {
                                let report = self.repair_barrier(
                                    namespace,
                                    &cohort,
                                    barrier.promotion_slot(scenario.promotion_winner()),
                                    false,
                                    false,
                                    barrier,
                                )?;
                                if report["held"] != true {
                                    continue;
                                }
                                if matches!(barrier, Barrier::PeerReply(_)) {
                                    held_promotion_reply =
                                        Some(report["status"]["held_peer_reply"].clone());
                                    if barrier == Barrier::PeerReply(PeerCut::Election) {
                                        election_retries = Some(
                                            report["status"]["get_lsn_retries"]
                                                .as_u64()
                                                .context("missing election retry count")?,
                                        );
                                    }
                                }
                            }
                            if let Some(cut) = scenario.lost_configuration() {
                                let report = self.repair_barrier(
                                    namespace,
                                    &cohort,
                                    cut.primary(),
                                    false,
                                    false,
                                    Barrier::ConfigurationReplay(cut),
                                )?;
                                if report["held"] != true {
                                    continue;
                                }
                                ensure!(
                                    !cut.admission() || copy_released,
                                    "admission preceded copy"
                                );
                            }
                            let lost_build = scenario == Scenario::LostBuildReplyFmRestart;
                            if lost_build {
                                let report =
                                    self.copy_barrier(namespace, &cohort, 1, false, false)?;
                                if report["held"] != true {
                                    continue;
                                }
                                check_copy_build(&cohort, &report)?;
                            }
                            let removal_primary = usize::from(scenario.secondary_first());
                            if unsent_removal || fail_removal {
                                let report = self.repair_barrier(
                                    namespace,
                                    &cohort,
                                    removal_primary,
                                    false,
                                    false,
                                    Barrier::IdleRemoval,
                                )?;
                                if report["held"] != true {
                                    continue;
                                }
                                ensure!(
                                    report["status"]["control_pending"]["fm_replies"] == 0,
                                    "removal already replied: {report}"
                                );
                                if fail_removal {
                                    self.repair_barrier(
                                        namespace,
                                        &cohort,
                                        removal_primary,
                                        false,
                                        true,
                                        Barrier::FailIdleRemoval,
                                    )?;
                                }
                            }
                            let held_reply = lost_build
                                || scenario.lost_configuration().is_some()
                                || unsent_removal;
                            // Do not serialize independent Pod inspections and operator
                            // verification inside the application's copy callback.
                            let (operator, pid) = std::thread::scope(|scope| -> Result<_> {
                                let owner = scope.spawn(|| self.operator_process(namespace));
                                restart =
                                    Some(self.pair_processes(namespace, &cohort, 1, scenario)?);
                                owner.join().expect("operator inspection panicked")
                            })?;
                            ensure!(
                                original_operator
                                    .as_ref()
                                    .is_none_or(|uid| uid == &operator)
                                    && restored.len() == scenario.repairs_before_restart(),
                                "unexpected operator or repair count at restart"
                            );
                            original_operator = Some(operator);
                            let cmd =
                                ["-n", namespace, "exec", "deployment/kuberic-operator", "--"];
                            self.kubectl(&[&cmd[..], &["/bin/kill", "-KILL", &pid]].concat())?;
                            if hold_successor_remove {
                                let until = Instant::now() + Duration::from_secs(12);
                                loop {
                                    let report = self.repair_barrier(
                                        namespace,
                                        &cohort,
                                        removal_primary,
                                        false,
                                        false,
                                        Barrier::IdleRemoval,
                                    )?;
                                    let status = &report["status"];
                                    if report["held"] == true
                                        && status["logical_replays"] == 1
                                        && status["logical_route"] == "Active"
                                    {
                                        break;
                                    }
                                    ensure!(
                                        Instant::now() < until,
                                        "missed activation in InDrop: {report}"
                                    );
                                    std::thread::sleep(Duration::from_millis(20));
                                }
                                self.repair_barrier(
                                    namespace,
                                    &cohort,
                                    removal_primary,
                                    false,
                                    true,
                                    Barrier::IdleRemoval,
                                )?;
                                role_released = true;
                            } else if release_during_negotiation {
                                let report = self.repair_barrier(
                                    namespace,
                                    &cohort,
                                    1,
                                    false,
                                    true,
                                    Barrier::NegotiatingCopy,
                                )?;
                                check_copy_build(&cohort, &report)?;
                                ensure!(
                                    report["status"]["logical_route"] == "Negotiating"
                                        && report["status"]["generations"]["send"] == 1,
                                    "copy released outside generation-one negotiation: {report}"
                                );
                                copy_released = true;
                            } else if held_reply {
                                let (slot, barrier) = if unsent_removal {
                                    (removal_primary, Barrier::IdleRemoval)
                                } else {
                                    scenario
                                        .lost_configuration()
                                        .map_or((1, Barrier::BuildReplay), |cut| {
                                            (cut.primary(), Barrier::ConfigurationReplay(cut))
                                        })
                                };
                                let until = Instant::now() + Duration::from_secs(6);
                                loop {
                                    let report = self.repair_barrier(
                                        namespace, &cohort, slot, false, false, barrier,
                                    )?;
                                    ensure!(
                                        report["held"] == true && Instant::now() < until,
                                        "missed logical FM loss: {report}"
                                    );
                                    let status = &report["status"];
                                    ensure!(
                                        status["generations"]["send"] == 1
                                            && status["generations"]["receive"] == 1,
                                        "inventory advanced before native completion: {status}"
                                    );
                                    if status["logical_route"] == "Disconnected" {
                                        break;
                                    }
                                    std::thread::sleep(Duration::from_millis(20));
                                }
                                self.repair_barrier(
                                    namespace, &cohort, slot, false, true, barrier,
                                )?;
                                copy_released |= lost_build;
                                role_released |= !lost_build;
                            }
                            if scenario.retains_voter_pod()
                                || scenario.retirement_restart() == Some(IdleRestart::Removed)
                            {
                                self.apply(&json!({
                                    "apiVersion":"rbac.authorization.k8s.io/v1", "kind":"Role",
                                    "metadata":{"namespace":namespace,"name":"kuberic-operator"},
                                    "rules":kuberic_operator::deploy::role_rules()
                                }))?;
                            }
                        } else if scenario.promotion_barrier().is_some()
                            && event["event"] == "promotion_release_ready"
                            && !role_released
                        {
                            let cohort = serde_json::from_value(event["cohort"].clone())?;
                            let barrier =
                                scenario.promotion_barrier().context("promotion barrier")?;
                            ensure!(
                                restart.is_some()
                                    && original_operator.as_ref()
                                        == Some(&self.operator_uid(namespace, 1)?),
                                "promotion release preceded operator restart"
                            );
                            let slot = barrier.promotion_slot(scenario.promotion_winner());
                            let report = self
                                .repair_barrier(namespace, &cohort, slot, false, false, barrier)?;
                            let other = self.inspect_survivor(namespace, &cohort, 2 - slot)?;
                            if report["status"]["logical_route"] != "Negotiating"
                                || other["logical_route"] != "Negotiating"
                            {
                                continue;
                            }
                            ensure!(
                                report["held"] == true
                                    && other["generations"]["receive"] == 1
                                    && other["generations"]["send"] == 1
                                    && held_promotion_reply
                                        .as_ref()
                                        .is_none_or(|original| original
                                            == &report["status"]["held_peer_reply"]),
                                "promotion escaped its original barrier: {report}; {other}"
                            );
                            if let Some(before) = election_retries {
                                let retries = report["status"]["get_lsn_retries"]
                                    .as_u64()
                                    .context("missing election retry count")?;
                                if retries == before {
                                    continue;
                                }
                                ensure!(retries > before, "election retry counter regressed");
                            }
                            self.repair_barrier(namespace, &cohort, slot, false, true, barrier)?;
                            role_released = true;
                        } else if scenario.restarts_fm()
                            && event["event"] == "restart_complete"
                            && !recovered
                        {
                            let cohort = serde_json::from_value(event["cohort"].clone())?;
                            let after = self.pair_processes(namespace, &cohort, 2, scenario)?;
                            if let Some(Barrier::Catchup(cut)) = scenario.promotion_barrier() {
                                let report = self.repair_barrier(
                                    namespace,
                                    &cohort,
                                    scenario.promotion_winner(),
                                    false,
                                    false,
                                    Barrier::Catchup(cut),
                                )?;
                                ensure!(
                                    report["held"] == false
                                        && (cut != CatchupCut::Install
                                            || report["installed"] == true),
                                    "original catch-up did not finish: {report}"
                                );
                            }
                            ensure!(
                                restart.as_ref() == Some(&after),
                                "operator restart changed process or protocol evidence: {restart:?} -> {after:?}"
                            );
                            self.apply(&json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"namespace":namespace,"name":"host-restored-2"},
                                "data":{"setUid":event["set_uid"]}}))?;
                            recovered = true;
                        } else if event["event"] == "node_authority_ready" && !node_access_verified
                        {
                            self.verify_node_access(namespace, &event, scenario)?;
                            node_access_verified = true;
                        } else if scenario.unequal_progress()
                            && event["event"] == "redirect_committed"
                            && !redirect_verified
                        {
                            self.verify_redirect(namespace, &event, scenario)?;
                            redirect_verified = true;
                        } else if event["event"] == "application_fault_ready" {
                            let cycle = event["cycle"].as_u64().context("fault cycle")?;
                            if !faults.contains_key(&cycle) {
                                ensure!(
                                    cycle == u64::try_from(faults.len())? && cycle < 2,
                                    "unexpected fault cycle"
                                );
                                let (operator, report) =
                                    self.crash_application(namespace, &event, scenario, recovered)?;
                                ensure!(
                                    original_operator
                                        .as_ref()
                                        .is_none_or(|original| original == &operator),
                                    "restoration changed the original operator"
                                );
                                original_operator = Some(operator);
                                faults.insert(
                                    cycle,
                                    json!({
                                        "cohort": event["cohort"], "report": report,
                                        "primary_endpoint": event["primary_endpoint"],
                                    }),
                                );
                            }
                        } else if event["event"] == "repair_complete" {
                            let cycle = event["cycle"].as_u64().context("repair cycle")?;
                            if !restored.contains(&cycle) {
                                ensure!(
                                    original_operator.as_ref()
                                        == Some(
                                            &self.operator_uid(namespace, u64::from(recovered))?
                                        ),
                                    "repair changed the original operator"
                                );
                                if self.verify_restoration(
                                    namespace,
                                    &event,
                                    faults.get(&cycle).context("repair has no original fault")?,
                                )? {
                                    restored.insert(cycle);
                                }
                            }
                        }
                    }
                }
            }
            if job["status"]["succeeded"].as_u64() == Some(1) {
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "KinD driver deadline: {}",
                job["status"]
            );
            // The data engine bounds copy callbacks at eight seconds. Poll
            // promptly while the host must detect a hold or release it.
            let waiting_for_barrier = !faults.is_empty()
                && ((matches!(
                    scenario,
                    Scenario::LostBuildReplyFmRestart | Scenario::RetryIdle { .. }
                ) && !copy_released)
                    || ((unsent_removal
                        || (fail_removal && restart.is_none())
                        || scenario.held_copy_slots().is_some()
                        || scenario.lost_configuration().is_some())
                        && !role_released));
            std::thread::sleep(if waiting_for_barrier {
                Duration::from_millis(200)
            } else {
                Duration::from_secs(2)
            });
        }
        let logs = self.kubectl(&["-n", namespace, "logs", "job/driver"])?;
        eprintln!("{logs}");
        let events: Vec<Value> = logs
            .lines()
            .filter(|line| line.starts_with('{'))
            .map(serde_json::from_str)
            .collect::<std::result::Result<_, _>>()?;
        if matches!(scenario, Scenario::RetryIdle { .. }) {
            ensure!(idle_crashed, "missing replacement crash");
        }
        let completed = events
            .iter()
            .find(|event| {
                event["event"] == "scenario_complete"
                    && event["scenario"] == scenario.name()
                    && event["resources_absent"] == true
            })
            .context("successful driver omitted final lifecycle verification")?;
        ensure!(
            !(scenario == Scenario::NodeAuthority || scenario.repairs_pair())
                || node_access_verified
                    && events
                        .iter()
                        .any(|event| event["event"] == "node_authority_access"
                            && event["set_uid"] == completed["set_uid"]
                            && event["read_only"] == true),
            "Node authority journey omitted actual credential-scope verification"
        );
        ensure!(
            (!scenario.restarts_fm() || recovered)
                && ((!unsent_removal
                    && !hold_successor_remove
                    && scenario.activation_slots().is_none()
                    && scenario.promotion_barrier().is_none()
                    && scenario.lost_configuration().is_none())
                    || role_released),
            "missing FM restart evidence"
        );
        if application_fault {
            ensure!(
                !scenario.unequal_progress() || redirect_verified,
                "missing native redirect"
            );
            ensure!(
                faults.keys().copied().collect::<Vec<_>>() == [0, 1]
                    && restored.iter().copied().collect::<Vec<_>>() == [0, 1],
                "application fault journey omitted verified native restoration"
            );
            ensure!(
                original_operator.as_ref()
                    == Some(&self.operator_uid(namespace, u64::from(recovered))?),
                "failover lost or restarted the original operator"
            );
            ensure!(
                events.iter().any(|event| matches!(
                    event["event"].as_str(),
                    Some("primary_app_failover" | "secondary_app_repair")
                ) && event["set_uid"] == completed["set_uid"]
                    && event["cohort"] == completed["cohort"]
                    && event["data_preserved"] == true
                    && event["writes_continued"] == true
                    && event["pair_replaced"] == true),
                "successful driver omitted actual application-crash repair evidence"
            );
        }
        if scenario == Scenario::Switchover {
            ensure!(
                ["primary_app_failover", "secondary_app_repair"]
                    .iter()
                    .all(|kind| {
                        events.iter().any(|event| {
                            event["event"] == *kind
                                && event["set_uid"] == completed["set_uid"]
                                && event["pair_replaced"] == true
                                && event["writes_continued"] == true
                        })
                    }),
                "switchover composition omitted post-handoff Primary or Secondary recovery"
            );
            ensure!(
                events
                    .iter()
                    .any(|event| event["event"] == "switchover_complete"
                        && event["set_uid"] == completed["set_uid"]
                        && event["cohort"] == completed["cohort"]
                        && event["data_preserved"] == true
                        && event["old_writer_revoked"] == true
                        && event["original_nodes_unchanged"] == true),
                "successful driver omitted native switchover evidence"
            );
        }
        ensure!(
            scenario == Scenario::DeleteDuringBootstrap
                || events
                    .iter()
                    .any(|event| event["event"] == "application_write_read"),
            "successful bootstrap omitted application write/read"
        );
        if scenario == Scenario::StaggeredShutdown {
            ensure!(
                completed["native_joined"] == true
                    && events
                        .iter()
                        .any(|event| event["event"] == "physical_cleanup"),
                "scripted qualification omitted native joining or physical cleanup"
            );
        } else {
            ensure!(
                completed["mode"] == "deployed-operator",
                "ordinary journey did not use the operator"
            );
            let logs = self.kubectl(&["-n", namespace, "logs", "deployment/kuberic-operator"])?;
            eprintln!("operator:\n{logs}");
            let operator_events: Vec<Value> = logs
                .lines()
                .filter(|line| line.starts_with('{'))
                .map(serde_json::from_str)
                .collect::<std::result::Result<_, _>>()?;
            verify_operator_cleanup(completed, &operator_events)?;
            if application_fault || scenario == Scenario::Switchover {
                let promoted = events
                    .iter()
                    .rev()
                    .find(|event| {
                        event["event"] == "primary_app_failover"
                            || event["event"] == "secondary_app_repair"
                            || event["event"] == "switchover_complete"
                    })
                    .context("missing repaired primary")?;
                ensure!(
                    operator_events
                        .iter()
                        .any(|event| event["event"] == "lifecycle_complete"
                            && event["set_uid"] == completed["set_uid"]
                            && event["primary_node_id"] == promoted["primary_node_id"]),
                    "native lifecycle completion did not retain the promoted primary"
                );
            }
        }
        ensure!(
            scenario != Scenario::StaggeredShutdown
                || events
                    .iter()
                    .any(|event| event["event"] == "staggered_node_shutdown"),
            "successful driver omitted independent staggered termination verification"
        );
        let remaining: Value = serde_json::from_str(&self.kubectl(&[
            "-n",
            namespace,
            "get",
            "pods,configmaps,services,kubericsets,serviceaccounts,roles,rolebindings",
            "-l",
            "operator.kuberic.io/set-uid",
            "-o",
            "json",
        ])?)?;
        ensure!(
            remaining["items"]
                .as_array()
                .context("owned object list")?
                .is_empty(),
            "host still observes owned workload resources"
        );
        ensure!(
            self.kubectl(&["-n", namespace, "get", "kubericsets", "-o", "name"])?
                .is_empty(),
            "host still observes the finalizing KubericSet"
        );
        Ok(())
    }

    fn peer_order(
        cohort: &kuberic_operator::FrozenCohort,
        scenario: Scenario,
    ) -> Result<[usize; 2]> {
        // Host::startup dials peers in ascending native Node ID order, not slot order.
        let primary = usize::from(scenario.secondary_first());
        let id = |i: usize| u128::from_str_radix(&cohort.allocation.nodes[i].node_id, 16);
        Ok(if id(primary)? < id(2)? {
            [primary, 2]
        } else {
            [2, primary]
        })
    }

    fn hold_peer_until_disconnect(
        &self,
        namespace: &str,
        cohort: &kuberic_operator::FrozenCohort,
        index: usize,
        victim: usize,
        instance: u64,
    ) -> Result<()> {
        self.original_pod(namespace, cohort, index)?;
        let gate = kuberic_operator::resources::runner_config(cohort, index)?
            .run_directory
            .join(format!(
                "kind-peer-{}-{instance}.block",
                cohort.allocation.nodes[victim].node_id
            ));
        self.kubectl(&[
            "-n",
            namespace,
            "exec",
            &cohort.allocation.nodes[index].pod_name,
            "-c",
            "node",
            "--",
            "touch",
            gate.to_str().context("peer gate")?,
        ])?;
        Ok(())
    }

    fn inspect_survivor(
        &self,
        namespace: &str,
        cohort: &kuberic_operator::FrozenCohort,
        index: usize,
    ) -> Result<Value> {
        self.original_pod(namespace, cohort, index)?;
        Ok(serde_json::from_str(&self.kubectl(&[
            "-n",
            namespace,
            "exec",
            &cohort.allocation.nodes[index].pod_name,
            "-c",
            "node",
            "--",
            "/opt/fube/kuberic-kind",
            "inspect-node",
            "--cohort",
            &serde_json::to_string(cohort)?,
            "--node-index",
            &index.to_string(),
        ])?)?)
    }

    fn pair_processes(
        &self,
        namespace: &str,
        cohort: &kuberic_operator::FrozenCohort,
        generation: i64,
        scenario: Scenario,
    ) -> Result<Vec<Value>> {
        let missing = scenario
            .removed_slot()
            .or_else(|| {
                scenario
                    .retirement_restart()
                    .map(|_| usize::from(!scenario.secondary_first()))
            })
            .or_else(|| {
                (scenario.needs_bootstrap() && generation == 1)
                    .then(|| usize::from(!scenario.secondary_first()))
            });
        let build = scenario.recovers_build();
        let held = scenario.lost_configuration().filter(|_| generation == 1);
        let snapshots = std::thread::scope(|scope| {
            let inspections: Vec<_> = (0..cohort.allocation.nodes.len())
                .filter(|&index| missing != Some(index))
                .map(|index| {
                    scope.spawn(move || {
                        let status = self.inspect_survivor(namespace, cohort, index)?;
                        Ok((index, status))
                    })
                })
                .collect();
            inspections
                .into_iter()
                .map(|task| task.join().expect("survivor inspection panicked"))
                .collect::<Result<Vec<_>>>()
        })?;
        let mut processes = Vec::new();
        for (index, status) in snapshots {
            ensure!(
                status["logical_route"] == "Active",
                "logical owner not active: {status}"
            );
            if scenario.retirement_restart() == Some(IdleRestart::BeforeRemove)
                && generation == 1
                && index == usize::from(scenario.secondary_first())
            {
                let idle = &cohort.bindings[1 - index].pair.replica;
                let copying = matches!(
                    scenario,
                    Scenario::RetryIdle {
                        cut: IdleCut::Copy,
                        ..
                    }
                );
                ensure!(
                    status["fm_quiescent"] == !scenario.unsent_add()
                        && status["remote_builds"]
                            .as_array()
                            .is_some_and(|builds| builds.iter().any(|b| b["replica_id"]
                                == idle.replica_id
                                && b["replica_instance"] == idle.replica_instance
                                && (if copying {
                                    b["result"].is_null()
                                } else {
                                    b["result"] == 0
                                })
                                && b["ready"] == !copying
                                && b["removal_started"] == false
                                && b["queued_replies"] == u64::from(scenario.unsent_add()))),
                    "missed the unremoved repair Idle: {status}"
                );
            }
            if scenario.unsent_add()
                || scenario.retirement_restart() == Some(IdleRestart::UnsentRemoval)
            {
                let primary = index == usize::from(scenario.secondary_first());
                ensure!(
                    status["logical_replays"] == u64::from(primary && generation == 2)
                        && status["control_pending"]["fm_replies"]
                            == u64::from(scenario.unsent_add() && primary && generation == 1)
                        && status["control_pending"]["uncertain"] == 0
                        && status["control_pending"]["in_flight"] == false,
                    "unexpected held removal replay or delivery at slot {index}: {status}"
                );
                if scenario.unsent_add() && primary {
                    // Only A.3 may add a build callback or a written Add reply.
                    for field in ["build_callbacks", "build_reply_writes"] {
                        let count = status[field].as_u64().context("missing Add counter")?;
                        processes.push(
                            count
                                .checked_sub(u64::from(generation == 2))
                                .context("missing A.3 build or result")?
                                .into(),
                        );
                    }
                }
            }
            if scenario.retirement_restart() == Some(IdleRestart::InDrop) {
                let pending = &status["pending_idle_removal"];
                let primary = usize::from(scenario.secondary_first());
                let idle = &cohort.bindings[1 - primary].pair.replica;
                ensure!(
                    status["logical_replays"] == 0
                        && status["control_pending"]["fm_replies"] == 0
                        && if generation == 1 && index == primary {
                            pending["replica_id"] == idle.replica_id
                                && pending["replica_instance"] == idle.replica_instance
                                && if matches!(
                                    scenario,
                                    Scenario::RetryIdle {
                                        cut: IdleCut::Copy,
                                        ..
                                    }
                                ) {
                                    pending["result"].is_null()
                                } else {
                                    pending["result"].as_i64().is_some_and(|r| r != 0)
                                }
                        } else {
                            pending.is_null()
                        },
                    "unexpected InDrop evidence at slot {index}: {status}"
                );
            }
            let redirect = scenario == Scenario::UndispatchedRedirectFmRestart;
            let first_dispatch = scenario == Scenario::FirstPromotionFmRestart || redirect;
            let barrier = scenario.promotion_barrier();
            if first_dispatch || barrier.is_some() {
                let winner = scenario.promotion_winner();
                let candidate = index == winner;
                let awaiting_election =
                    first_dispatch || barrier == Some(Barrier::PeerReply(PeerCut::Election));
                let remote_lsn = i64::from(!scenario.unequal_progress());
                // A candidate waiting for a held GetLSNReply can retry the
                // same query. Count only deliveries not matched by the RA.
                let mut queries = status["get_lsn_submissions"]
                    .as_u64()
                    .context("missing election query count")?;
                if first_dispatch {
                    ensure!(
                        (queries > 0)
                            == ((candidate && redirect) || (!candidate && generation == 2)),
                        "unexpected election traffic before or after first dispatch: {status}"
                    );
                    // Keep C's exact E1 count across takeover. B may receive
                    // retries of C's new E2 query on the successor generation.
                    if !candidate {
                        queries = 0;
                    }
                } else if !candidate && awaiting_election {
                    let retries = status["get_lsn_retries"]
                        .as_u64()
                        .context("missing election retry count")?;
                    ensure!(
                        queries > retries,
                        "missing original election query: {status}"
                    );
                    queries -= retries;
                }
                // Compare the original survivors across promotion and the
                // separate admission epoch, not the replaced Primary slot.
                processes.push(json!([
                    status["application_pid"],
                    status["runtime_root"],
                    status["replica_id"],
                    status["replica_instance"],
                    status["replication_endpoint"],
                    queries
                ]));
                ensure!(
                    status["logical_replays"]
                        == u64::from(!first_dispatch && candidate && generation == 2)
                        && status["build_callbacks"] == u64::from(candidate && generation == 2)
                        && status["primary_callbacks"]
                            == u64::from(candidate && (generation == 2 || !awaiting_election)),
                    "unexpected promotion replay or replacement copy: {status}"
                );
                if generation == 2 {
                    ensure!(
                        status["fm_instance"] == 2
                            && status["generations"]["send"] == 2
                            && status["generations"]["receive"] == 2
                            && status["generations"]["pending_uploads"] == 0
                            && status["control_unknown"] == false
                            && status["host_replacement_count"] == 0
                            && status["peers_connected"] == 2
                            && status["held_peer_reply"].is_null()
                            && status["queued_failover_replies"] == 0
                            && status["replica_epoch"]["configuration"]
                                == scenario.promotion_epoch() + 1
                            && status["local_configuration_complete"] == true
                            && status["configuration_members"] == 3
                            && status["replica_role"] == if candidate { 4 } else { 3 }
                            && status["primary_swap_stage"] == "Complete"
                            && (!candidate
                                || (status["failover_progress"]
                                    == json!({"local":1,"remote":[remote_lsn]})
                                    && status["failover_activation_acks"] == 1
                                    && status["service_endpoint"]
                                        == format!(
                                            "{}:{}",
                                            cohort.bindings[winner].ip,
                                            cohort.allocation.spec.client_port
                                        ))),
                        "incomplete logical promotion or readmission: {status}"
                    );
                    continue;
                }
                ensure!(
                    status["fm_instance"] == 1
                        && status["generations"]["send"] == 1
                        && status["generations"]["receive"] == 1
                        && status["generations"]["pending_uploads"] == 0
                        && status["fm_connected"] == (generation == 1)
                        && status["host_replacement_count"] == 0
                        && status["peers_connected"] == 1
                        && status["get_lsn_submissions"].is_u64()
                        && status["activate_submissions"].is_u64()
                        && status["replica_epoch"]["configuration"]
                            == if redirect {
                                0x2_0000_0003_i64
                            } else if first_dispatch {
                                0x1_0000_0002_i64
                            } else {
                                scenario.promotion_epoch()
                            },
                    "unexpected promotion session at slot {index}: {status}"
                );
                if first_dispatch {
                    ensure!(
                        status["replica_role"] == 3
                            && status["service_endpoint"] == ""
                            && if redirect && !candidate {
                                status["primary_swap_stage"] == "ChangeConfiguration"
                            } else {
                                status["primary_swap_stage"].is_null()
                            }
                            && status["local_configuration_complete"] == true
                            && status["configuration_members"] == 3
                            && status["control_pending"]["fm_replies"] == 0,
                        "promotion already dispatched at slot {index}: {status}"
                    );
                    continue;
                }
                let barrier = barrier.context("missing promotion barrier")?;
                if let Barrier::PeerReply(cut) = barrier {
                    let reply = &status["held_peer_reply"];
                    let progress = &status["failover_progress"];
                    let stage = &status["primary_swap_stage"];
                    let (candidate_stage, survivor_stage) = match cut {
                        PeerCut::Election => ("GetLsn", None),
                        PeerCut::Deactivation => ("Deactivate", Some("Deactivated")),
                        PeerCut::Activation => ("Activate", Some("Complete")),
                    };
                    ensure!(
                        status["logical_replays"] == 0
                            && status["queued_failover_replies"].as_u64().unwrap_or(0) == 0
                            && if candidate {
                                status["replica_role"] == 4
                                    && stage == candidate_stage
                                    && status["failover_activation_acks"] == 0
                                    && progress["local"] == 1
                                    && reply.is_null()
                                    && if cut == PeerCut::Election {
                                        progress["remote"] == json!([])
                                            && status["service_endpoint"] == ""
                                    } else {
                                        progress["remote"] == json!([remote_lsn])
                                            && status["service_endpoint"]
                                                == format!(
                                                    "{}:{}",
                                                    cohort.bindings[winner].ip,
                                                    cohort.allocation.spec.client_port
                                                )
                                    }
                            } else {
                                status["replica_role"] == 3
                                    && status["get_lsn_submissions"]
                                        .as_u64()
                                        .is_some_and(|n| n > 0)
                                    && reply["kind"] == cut.reply()
                                    && reply["id"].is_string()
                                    && reply["operation"].is_u64()
                                    && status["fm_quiescent"] == false
                                    && stage == &json!(survivor_stage)
                                    && (cut != PeerCut::Activation
                                        || status["last_activate_generation"] == 1)
                            },
                        "wrong interrupted peer exchange at slot {index}: {status}"
                    );
                } else {
                    ensure!(
                        if candidate {
                            status["replica_role"] == 4
                                && status["failover_progress"]
                                    == json!({"local":1,"remote":[remote_lsn]})
                                && status["primary_swap_stage"] == "Catchup"
                                && if matches!(barrier, Barrier::Catchup(_)) {
                                    status["service_endpoint"]
                                        == format!(
                                            "{}:{}",
                                            cohort.bindings[index].ip,
                                            cohort.allocation.spec.client_port
                                        )
                                } else {
                                    status["service_endpoint"] == ""
                                }
                        } else {
                            status["replica_role"] == 3
                                && status["primary_swap_stage"].is_null()
                                && status["get_lsn_submissions"]
                                    .as_u64()
                                    .is_some_and(|n| n > 0)
                        },
                        "unexpected interrupted election at slot {index}: {status}"
                    );
                }
                continue;
            }
            if matches!(
                scenario,
                Scenario::PendingPromotionFmRestart
                    | Scenario::RedirectedPromotionFmRestart
                    | Scenario::RedirectedRemovalFmRestart
                    | Scenario::PromotedActivationFmRestart
                    | Scenario::LostConfigurationReply(
                        ConfigurationCut::Promotion
                            | ConfigurationCut::RedirectedPromotion
                            | ConfigurationCut::PromotedAdmission
                    )
            ) {
                let winner = scenario.promotion_winner();
                if scenario.unequal_progress() {
                    ensure!(
                        status["primary_callbacks"] == u64::from(index == winner)
                            && (index != winner
                                || status["failover_progress"] == json!({"local":1,"remote":[0]})),
                        "redirected election or role changed: {status}"
                    );
                }
                if index == winner {
                    ensure!(
                        status["primary_swap_stage"]
                            == if held.is_some_and(ConfigurationCut::promotion) {
                                "End"
                            } else {
                                "Complete"
                            }
                            && status["replica_role"] == 4
                            && status["failover_progress"]["local"]
                                .as_i64()
                                .is_some_and(|lsn| lsn >= 0)
                            && status["failover_progress"]["remote"]
                                .as_array()
                                .is_some_and(|lsns| lsns.len() == 1
                                    && lsns[0].as_i64().is_some_and(|lsn| lsn >= 0))
                            && status["service_endpoint"]
                                == format!(
                                    "{}:{}",
                                    cohort.bindings[index].ip, cohort.allocation.spec.client_port
                                ),
                        "unexpected promotion stage or progress: {status}"
                    );
                    processes.push(status["failover_progress"].clone());
                } else if index == 2 - winner {
                    ensure!(
                        status["replica_role"] == 3
                            && status["get_lsn_submissions"]
                                .as_u64()
                                .is_some_and(|n| n > 0),
                        "surviving Secondary never received the original election query"
                    );
                }
            }
            if let Some((fresh, primary)) = scenario.activation_slots() {
                let promoted = scenario == Scenario::PromotedActivationFmRestart;
                let epoch = if promoted {
                    0x2_0000_0004_i64
                } else {
                    0x1_0000_0004_i64
                };
                let stage = match (generation, index) {
                    (1, i) if i == primary => "Activate",
                    (1, i) if i == fresh => "Secondary",
                    _ => "Complete",
                };
                ensure!(
                    status["replica_epoch"]["configuration"] == epoch
                        && status["replica_role"] == if index == primary { 4 } else { 3 }
                        && status["local_configuration_stage"] == stage
                        && (index != primary || status["activation_acks"] == generation)
                        && status["activate_submissions"].is_u64()
                        && status["get_lsn_submissions"].is_u64(),
                    "unexpected native activation: {status}"
                );
                processes.push(status["get_lsn_submissions"].clone());
                processes.push(status["build_callbacks"].clone());
                // The Node's native retry timer may resend Activate. Count
                // accepted FM replays separately from peer deliveries.
                ensure!(
                    status["logical_replays"] == u64::from(index == primary && generation == 2),
                    "unexpected FM activation replay: {status}"
                );
                if index == fresh {
                    ensure!(
                        status["last_activate_generation"] == 1,
                        "replacement did not receive the current generation's Activate: {status}"
                    );
                    if generation == 2 {
                        ensure!(
                            status["delayed_activate"] == false
                                && status["control_pending"]["held_input"] == 0
                                && status["activate_submissions"]
                                    .as_u64()
                                    .is_some_and(|n| n >= 3),
                            "late Activate did not drain through the original peer: {status}"
                        );
                    }
                } else {
                    processes.push(status["activate_submissions"].clone());
                }
            }
            ensure!(
                status["fm_instance"] == generation
                    && status["generations"]["send"] == generation
                    && status["generations"]["receive"] == generation
                    && status["generations"]["pending_uploads"] == 0
                    && status["host_replacement_count"] == 0
                    && status["control_unknown"] == false
                    && status["peers_connected"]
                        == if missing.is_some()
                            && generation == 1
                            && !scenario.copying_at_restart()
                            && scenario.bootstrap_cut().is_none()
                            && (scenario.held_peer_instance().is_none()
                                || index == Self::peer_order(cohort, scenario)?[1])
                        {
                            1
                        } else {
                            2
                        }
                    && status["fm_connected"] == true,
                "incomplete FM fence: {status}"
            );
            if let Some(cut) = scenario.lost_configuration() {
                let primary = index == cut.primary();
                ensure!(
                    status["logical_replays"] == u64::from(primary && generation == 2)
                        && status["replica_role"] == if primary { 4 } else { 3 }
                        && status["get_lsn_submissions"].is_u64(),
                    "wrong configuration replay or election at slot {index}: {status}"
                );
                processes.push(status["get_lsn_submissions"].clone());
                if cut.admission() {
                    ensure!(
                        status["local_configuration_stage"]
                            == if primary && held.is_some() {
                                "End"
                            } else {
                                "Complete"
                            }
                            && status["configuration_members"] == 3
                            && status["activate_submissions"].is_u64(),
                        "admission replay did not retain all three members: {status}"
                    );
                    processes.push(status["activate_submissions"].clone());
                    processes.push(status["build_callbacks"].clone());
                }
            }
            if build {
                let primary = usize::from(scenario.secondary_first());
                if (scenario.first_build() || scenario.needs_bootstrap()) && index == 1 - primary {
                    let assigned = &cohort.bindings[index].pair.replica;
                    ensure!(
                        status["control_bootstrapped"] == true
                            && if generation == 1 {
                                status["replica_id"].is_null()
                                    && status["replica_epoch"].is_null()
                                    && status["fm_quiescent"] == true
                            } else {
                                status["replica_id"] == assigned.replica_id
                                    && status["replica_instance"] == assigned.replica_instance
                                    && status["replica_role"] == 3
                                    && status["application_pid"].is_u64()
                            },
                        "expected the empty replacement followed by its first admission: {status}"
                    );
                    if !scenario.needs_bootstrap() {
                        processes.push(status["node"].clone());
                    }
                    continue;
                }
                let role = if index == primary {
                    4
                } else if index == 1 - primary && generation == 1 {
                    2
                } else {
                    3
                };
                let epoch = if scenario.secondary_first() {
                    0x1_0000_0002_i64
                } else {
                    0x2_0000_0002_i64
                };
                ensure!(
                    status["replica_epoch"]["data_loss"] == 1
                        && status["replica_epoch"]["configuration"] == epoch + generation
                        && status["replica_role"] == role,
                    "unexpected build or admission state: {status}"
                );
                // A first dispatch also runs the application build, unlike replay.
                let replay = i64::from(index == primary && generation == 2);
                let held_replays = if scenario == Scenario::LostBuildReplyFmRestart {
                    replay
                } else {
                    0
                };
                ensure!(
                    status["logical_replays"] == held_replays,
                    "wrong held build replay: {status}"
                );
                let builds = status["build_callbacks"]
                    .as_u64()
                    .context("missing application build count")?;
                let fresh = scenario.first_build() || scenario.needs_bootstrap();
                let first = u64::from(fresh && index == primary && generation == 2);
                let expected_builds = if scenario.secondary_first() { 3 } else { 1 }
                    + u64::from(matches!(scenario, Scenario::RetryIdle { .. }))
                    - u64::from(fresh && generation == 1);
                ensure!(
                    index != primary || builds == expected_builds,
                    "missing original builds or repeated copy: {status}"
                );
                processes.push((builds - first).into());
                let count = status["build_reply_writes"]
                    .as_i64()
                    .context("missing build traffic count")?;
                ensure!(count >= replay, "missing build replay: {status}");
                processes.push((count - replay).into());
            } else if let Some(slot) = missing {
                if matches!(
                    scenario,
                    Scenario::PendingPromotionFmRestart
                        | Scenario::RedirectedPromotionFmRestart
                        | Scenario::RedirectedRemovalFmRestart
                ) {
                    ensure!(
                        status["get_lsn_submissions"].is_u64(),
                        "missing election count"
                    );
                    processes.push(status["get_lsn_submissions"].clone());
                    ensure!(
                        status["logical_replays"] == 0,
                        "unexpected held promotion: {status}"
                    );
                }
                if matches!(
                    scenario,
                    Scenario::PendingRemovalFmRestart
                        | Scenario::LostConfigurationReply(ConfigurationCut::Removal)
                ) {
                    ensure!(
                        status["local_configuration_stage"]
                            == if index == 1 && held == Some(ConfigurationCut::Removal) {
                                "End"
                            } else {
                                "Complete"
                            }
                            && status["configuration_members"] == generation + 1
                            && status["replica_role"] == if index == 1 { 4 } else { 3 }
                            && status["primary_swap_stage"].is_null()
                            && status["get_lsn_submissions"].is_u64(),
                        "unexpected native Secondary removal or promotion: {status}"
                    );
                    processes.push(status["get_lsn_submissions"].clone());
                }
                let removal_epoch = if slot == cohort.fm_config()?.primary_index()? {
                    if generation == 1 {
                        ensure!(
                            status["primary_swap_stage"]
                                == if index == scenario.promotion_winner()
                                    && held.is_some_and(ConfigurationCut::promotion)
                                {
                                    "End"
                                } else {
                                    "Complete"
                                }
                                && status["failover_progress"].is_object(),
                            "operator fault preceded native failover completion: {status}"
                        );
                    }
                    scenario.promotion_epoch()
                } else {
                    0x1_0000_0003_i64
                };
                ensure!(
                    status["replica_epoch"]["data_loss"] == 1
                        && status["replica_epoch"]["configuration"]
                            == removal_epoch + generation - 1,
                    "unexpected removal or readmission epoch: {status}"
                );
            }
            processes.push(json!([
                status["application_pid"],
                status["runtime_root"],
                status["replica_id"],
                status["replica_instance"],
                if build {
                    Value::Null
                } else {
                    status["replica_role"].clone()
                },
                status["service_endpoint"],
                status["replication_endpoint"],
                if missing.is_some() || build {
                    Value::Null
                } else {
                    status["replica_epoch"].clone()
                }
            ]));
        }
        Ok(processes)
    }

    fn operator_process(&self, namespace: &str) -> Result<(String, String)> {
        let uid = self.operator_uid(namespace, 0)?;
        let cmd = ["-n", namespace, "exec", "deployment/kuberic-operator", "--"];
        let children = self.kubectl(&[&cmd[..], &["cat", "/proc/1/task/1/children"]].concat())?;
        let pid = children.trim().parse::<u32>()?;
        let executable =
            self.kubectl(&[&cmd[..], &["readlink", &format!("/proc/{pid}/exe")]].concat())?;
        ensure!(
            pid > 1 && executable.trim() == "/opt/kuberic/kuberic-operator",
            "not the owned operator"
        );
        Ok((uid, pid.to_string()))
    }

    fn operator_uid(&self, namespace: &str, restarts: u64) -> Result<String> {
        let pods: Value = serde_json::from_str(&self.kubectl(&[
            "-n",
            namespace,
            "get",
            "pods",
            "-l",
            "app.kubernetes.io/name=kuberic-operator",
            "-o",
            "json",
        ])?)?;
        let pods = pods["items"].as_array().context("operator Pods")?;
        ensure!(
            pods.len() == 1,
            "qualification requires one original operator Pod"
        );
        ensure!(
            pods[0]["status"]["containerStatuses"]
                .as_array()
                .is_some_and(|containers| containers.len() == 1
                    && containers[0]["restartCount"] == restarts
                    && containers[0]["state"]["running"].is_object()),
            "original operator is not continuously running"
        );
        Ok(pods[0]["metadata"]["uid"]
            .as_str()
            .context("operator UID")?
            .into())
    }

    fn crash_application(
        &self,
        namespace: &str,
        event: &Value,
        scenario: Scenario,
        recovered: bool,
    ) -> Result<(String, Value)> {
        let secondary = if scenario == Scenario::Switchover {
            !event["primary_loss"]
                .as_bool()
                .context("post-handoff lost role")?
        } else {
            scenario.secondary_first() && event["cycle"] == 0
        };
        let cohort: kuberic_operator::FrozenCohort =
            serde_json::from_value(event["cohort"].clone())?;
        cohort.fm_config()?;
        let index = usize::try_from(event["victim"].as_u64().context("fault victim")?)?;
        ensure!(index < cohort.bindings.len(), "foreign fault victim");
        let expected_epoch = if scenario == Scenario::Switchover {
            Some(
                event["configuration_epoch"]
                    .as_i64()
                    .context("post-handoff configuration epoch")?,
            )
        } else {
            None
        };
        let set: kuberic_operator::KubericSet = serde_json::from_str(&self.kubectl(&[
            "-n",
            namespace,
            "get",
            "kubericset",
            &cohort.allocation.resource_name,
            "-o",
            "json",
        ])?)?;
        ensure!(
            set.uid().as_deref() == Some(&cohort.allocation.resource_uid)
                && set.namespace().as_deref() == Some(namespace)
                && event["set_uid"] == cohort.allocation.resource_uid
                && set
                    .status
                    .as_ref()
                    .is_some_and(|status| status.cohort().as_ref() == Some(&cohort)
                        && status.phase == kuberic_operator::ControllerPhase::Serving
                        && expected_epoch
                            .is_none_or(|epoch| status.configuration_epoch == Some(epoch))
                        && (status.primary_node_id.as_ref()
                            == Some(&cohort.allocation.nodes[index].node_id))
                            != secondary),
            "fault request changed original Serving authority"
        );
        self.original_pod(namespace, &cohort, index)?;
        if let Some(instance) = scenario
            .held_peer_instance()
            .filter(|_| event["cycle"] == 0)
        {
            let [_, second] = Self::peer_order(&cohort, scenario)?;
            self.hold_peer_until_disconnect(namespace, &cohort, second, index, instance)?;
        }
        if scenario.unsent_add() && event["cycle"] == 0 {
            self.repair_barrier(
                namespace,
                &cohort,
                1 - index,
                true,
                false,
                Barrier::UnsentAdd,
            )?;
        } else if matches!(
            scenario,
            Scenario::RetryIdle {
                cut: IdleCut::Copy,
                ..
            }
        ) && event["cycle"] == 0
        {
            self.copy_barrier(namespace, &cohort, 1 - index, true, false)?;
        } else if let Some((_, primary)) =
            scenario.held_copy_slots().filter(|_| event["cycle"] == 0)
        {
            self.repair_barrier(
                namespace,
                &cohort,
                primary,
                true,
                false,
                Barrier::Activation,
            )?;
        } else if let Some(cut) = scenario
            .lost_configuration()
            .filter(|_| event["cycle"] == 0)
        {
            self.repair_barrier(
                namespace,
                &cohort,
                cut.primary(),
                true,
                false,
                Barrier::ConfigurationReplay(cut),
            )?;
        } else if let Some(barrier) = scenario.promotion_barrier().filter(|_| event["cycle"] == 0) {
            self.repair_barrier(
                namespace,
                &cohort,
                barrier.promotion_slot(scenario.promotion_winner()),
                true,
                false,
                barrier,
            )?;
        } else if scenario == Scenario::LostBuildReplyFmRestart && event["cycle"] == 0 {
            self.copy_barrier(
                namespace,
                &cohort,
                cohort.fm_config()?.primary_index()?,
                true,
                false,
            )?;
        }
        let name = &cohort.allocation.nodes[index].pod_name;
        let operator = self.operator_uid(namespace, u64::from(recovered))?;
        let encoded = serde_json::to_string(&cohort)?;
        let slot = index.to_string();
        let mut args = vec![
            "-n",
            namespace,
            "exec",
            name,
            "-c",
            "node",
            "--",
            "/opt/fube/kuberic-kind",
            if secondary {
                "crash-secondary-app"
            } else {
                "crash-primary-app"
            },
            "--cohort",
            &encoded,
            "--node-index",
            &slot,
        ];
        let host_fault = scenario.repairs_pair() && event["cycle"] == 1;
        if host_fault {
            args.push("--host");
        }
        let logs = self.kubectl(&args)?;
        let report: Value = serde_json::from_str(logs.trim())?;
        ensure!(
            report["event"]
                == if secondary {
                    "secondary_app_crashed"
                } else {
                    "primary_app_crashed"
                }
                && report["set_uid"] == cohort.allocation.resource_uid
                && report["pod_uid"] == cohort.bindings[index].pod_uid
                && report["host_fault"] == host_fault
                && report["application_pid"]
                    .as_u64()
                    .is_some_and(|pid| pid > 1),
            "fault injector omitted original application-crash evidence"
        );
        eprintln!("{logs}");
        Ok((operator, report))
    }

    fn original_pod(
        &self,
        namespace: &str,
        cohort: &kuberic_operator::FrozenCohort,
        index: usize,
    ) -> Result<k8s_openapi::api::core::v1::Pod> {
        ensure!(
            cohort.allocation.namespace == namespace && index < cohort.bindings.len(),
            "foreign original Pod scope"
        );
        let name = &cohort.allocation.nodes[index].pod_name;
        let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_str(
            &self.kubectl(&["-n", namespace, "get", "pod", name, "-o", "json"])?,
        )?;
        ensure!(
            pod.uid().as_deref() == Some(&cohort.bindings[index].pod_uid)
                && pod.metadata.deletion_timestamp.is_none()
                && pod
                    .owner_references()
                    .iter()
                    .any(|owner| owner.controller == Some(true)
                        && owner.uid == cohort.allocation.resource_uid)
                && pod.labels().get(kuberic_operator::resources::POD_UID)
                    == Some(&cohort.bindings[index].pod_uid)
                && pod.status.as_ref().is_some_and(|status| status
                    .container_statuses
                    .as_ref()
                    .is_some_and(|containers| containers.len() == 1
                        && containers[0].restart_count == 0
                        && containers[0]
                            .state
                            .as_ref()
                            .is_some_and(|state| state.running.is_some()))),
            "fault target is not the running original Pod"
        );
        Ok(pod)
    }

    fn copy_barrier(
        &self,
        namespace: &str,
        cohort: &kuberic_operator::FrozenCohort,
        index: usize,
        hold: bool,
        release: bool,
    ) -> Result<Value> {
        self.repair_barrier(namespace, cohort, index, hold, release, Barrier::Copy)
    }

    fn wait_copy_cancelled(
        &self,
        namespace: &str,
        cohort: &kuberic_operator::FrozenCohort,
        primary: usize,
        generation: u64,
    ) -> Result<()> {
        let idle = &cohort.bindings[1 - primary].pair.replica;
        let until = Instant::now() + Duration::from_secs(8);
        loop {
            let report = self.copy_barrier(namespace, cohort, primary, false, false)?;
            let status = &report["status"];
            // The callback marker can precede the next Node status snapshot.
            if report["retired"] == "cancelled"
                && status["logical_route"] == "Active"
                && status["fm_instance"] == generation
                && status["generations"]["send"] == generation
                && status["generations"]["receive"] == generation
                && status["remote_builds"].as_array().is_some_and(|builds| {
                    builds.iter().any(|b| {
                        b["replica_id"] == idle.replica_id
                            && b["replica_instance"] == idle.replica_instance
                            && b["removal_started"] == true
                    })
                })
            {
                return Ok(());
            }
            ensure!(
                Instant::now() < until && report["retired"] != "completed",
                "missing generation {generation} copy cancellation: {report}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn repair_barrier(
        &self,
        namespace: &str,
        cohort: &kuberic_operator::FrozenCohort,
        index: usize,
        hold: bool,
        release: bool,
        barrier: Barrier,
    ) -> Result<Value> {
        self.original_pod(namespace, cohort, index)?;
        let serialized = serde_json::to_string(cohort)?;
        let index_text = index.to_string();
        let mut arguments = vec![
            "-n",
            namespace,
            "exec",
            &cohort.allocation.nodes[index].pod_name,
            "-c",
            "node",
            "--",
            "/opt/fube/kuberic-kind",
            "copy-barrier",
            "--cohort",
            &serialized,
            "--node-index",
            &index_text,
        ];
        if hold {
            arguments.push("--hold");
        }
        if release {
            arguments.push("--release");
        }
        match barrier {
            Barrier::Copy => {}
            Barrier::UnsentAdd => arguments.push("--unsent-add"),
            Barrier::IdleRemoval => arguments.push("--idle-removal"),
            Barrier::FailIdleRemoval => arguments.extend(["--idle-removal", "--fail-removal"]),
            Barrier::BuildReplay => arguments.push("--build-replay"),
            Barrier::NegotiatingCopy => arguments.extend(["--build-replay", "--during-copy"]),
            Barrier::ConfigurationReplay(cut) => {
                arguments.extend(["--configuration-replay", cut.argument()])
            }
            Barrier::Activation => arguments.push("--activation"),
            Barrier::Promotion => arguments.push("--promotion"),
            Barrier::Catchup(cut) => arguments.extend(["--catchup", cut.argument()]),
            Barrier::PeerReply(cut) => arguments.extend(["--peer-reply", cut.argument()]),
        }
        let report: Value = serde_json::from_str(&self.kubectl(&arguments)?)?;
        ensure!(
            report["event"] == "copy_barrier"
                && report["set_uid"] == cohort.allocation.resource_uid
                && report["pod_uid"] == cohort.bindings[index].pod_uid
                && report["node_index"].as_u64() == Some(u64::try_from(index)?),
            "copy barrier changed original ownership"
        );
        Ok(report)
    }

    fn verify_restoration(&self, namespace: &str, event: &Value, fault: &Value) -> Result<bool> {
        let cohort: kuberic_operator::FrozenCohort =
            serde_json::from_value(event["cohort"].clone())?;
        cohort.fm_config()?;
        let victim = usize::try_from(event["victim"].as_u64().context("repair victim")?)?;
        ensure!(
            victim < cohort.bindings.len()
                && fault["report"]["node_index"].as_u64() == Some(u64::try_from(victim)?),
            "repair changed original fault scope"
        );
        let previous: kuberic_operator::FrozenCohort =
            serde_json::from_value(fault["cohort"].clone())?;
        ensure!(
            cohort.allocation == previous.allocation
                && cohort.bindings[victim].pod_uid != previous.bindings[victim].pod_uid
                && cohort.bindings[victim].ip != previous.bindings[victim].ip
                && (0..3)
                    .filter(|i| *i != victim)
                    .all(|i| cohort.bindings[i] == previous.bindings[i]),
            "replacement did not preserve both survivors"
        );
        for (index, node) in cohort.allocation.nodes.iter().enumerate() {
            self.original_pod(namespace, &cohort, index)?;
            let status: Value = serde_json::from_str(&self.kubectl(&[
                "-n",
                namespace,
                "exec",
                &node.pod_name,
                "-c",
                "node",
                "--",
                "/opt/fube/kuberic-kind",
                "inspect-node",
                "--cohort",
                &serde_json::to_string(&cohort)?,
                "--node-index",
                &index.to_string(),
            ])?)?;
            ensure!(
                status["control_unknown"] == false
                    && status["fm_connected"] == true
                    && status["peers_connected"] == 2,
                "repair lost original native control: {status}"
            );
            if status["replica_phase"] != "Ready"
                || status["local_configuration_complete"] != true
                || status["configuration_members"] != 3
            {
                return Ok(false);
            }
            if index == victim {
                let old = &fault["report"];
                if status["replica_id"] == old["replica_id"] {
                    return Ok(false);
                }
                let pair = &cohort.fm_config()?.nodes[index];
                ensure!(
                    status["replica_id"] == pair.replica_id
                        && status["replica_instance"] == pair.replica_instance
                        && status["host_replacement_count"] == 0,
                    "unexpected replacement status: {status}"
                );
            }
        }
        self.apply(&json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {
            "namespace": namespace, "name": format!("host-restored-{}", event["cycle"].as_u64().context("repair cycle")?)
        }, "data": {"setUid": cohort.allocation.resource_uid}}))?;
        Ok(true)
    }
}

fn check_copy_build(cohort: &kuberic_operator::FrozenCohort, report: &Value) -> Result<()> {
    let config = cohort.fm_config()?;
    let target = config
        .nodes
        .iter()
        .find(|n| n.identity.instance == 2)
        .context("missing copy target")?;
    let epoch = if target.identity.id == config.primary_node_id {
        0x2_0000_0003_i64
    } else {
        0x1_0000_0003_i64
    };
    let primary = &report["status"];
    let mut builds = primary["remote_builds"]
        .as_array()
        .context("missing Primary build history")?
        .iter()
        .filter(|build| build["replica_id"] == target.replica_id);
    let build = builds.next().context("missing replacement build")?;
    ensure!(
        target.identity.instance == 2
            && builds.next().is_none()
            && primary["fm_instance"] == 1
            && primary["generations"]["receive"] == 1
            && build["replica_instance"] == target.replica_instance
            && build["epoch"]["configuration"] == epoch
            && report["held"] == true
            && build["result"].is_null()
            && build["queued_replies"] == 0,
        "unexpected original-session build evidence: {report}"
    );
    Ok(())
}

fn scenario_resources(
    namespace: &str,
    cluster: &str,
    image: &str,
    scenario: Scenario,
) -> Result<Value> {
    let arguments = [
        "run".to_owned(),
        "--scenario".to_owned(),
        serde_json::to_string(&scenario)?,
    ];
    let scripted = scenario == Scenario::StaggeredShutdown;
    let mut rules = if scripted {
        let mut rules = kuberic_operator::deploy::role_rules();
        rules
            .as_array_mut()
            .context("controller RBAC rules")?
            .push(json!({
                "apiGroups": ["operator.kuberic.io"], "resources": ["kubericsets"],
                "verbs": ["create", "delete"]
            }));
        rules
    } else {
        json!([
            {"apiGroups": ["operator.kuberic.io"], "resources": ["kubericsets"],
             "verbs": ["get", "list", "create", "delete"]},
            {"apiGroups": [""], "resources": ["pods", "configmaps", "services"],
             "verbs": ["get", "list"]},
            {"apiGroups": ["discovery.k8s.io"], "resources": ["endpointslices"],
             "verbs": ["get", "list"]}
        ])
    };
    if scenario == Scenario::Switchover {
        rules
            .as_array_mut()
            .context("driver RBAC rules")?
            .push(json!({
                "apiGroups": ["operator.kuberic.io"], "resources": ["kubericsets/status"],
                "verbs": ["patch"]
            }));
    }
    let mut resources = json!({"apiVersion": "v1", "kind": "List", "items": [
        {"apiVersion": "v1", "kind": "Namespace", "metadata": {
            "name": namespace, "labels": {"testing.kuberic.io/kind-owned": cluster}}},
        {"apiVersion": "v1", "kind": "ServiceAccount", "metadata": {
            "name": "driver", "namespace": namespace}},
        {"apiVersion": "rbac.authorization.k8s.io/v1", "kind": "Role",
         "metadata": {"name": "driver", "namespace": namespace}, "rules": rules},
        {"apiVersion": "rbac.authorization.k8s.io/v1", "kind": "RoleBinding",
         "metadata": {"name": "driver", "namespace": namespace},
         "roleRef": {"apiGroup": "rbac.authorization.k8s.io", "kind": "Role", "name": "driver"},
         "subjects": [{"kind": "ServiceAccount", "name": "driver", "namespace": namespace}]},
        {"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": "driver", "namespace": namespace},
         "spec": {"backoffLimit": 0, "activeDeadlineSeconds": 540, "template": {
            "spec": {"restartPolicy": "Never", "serviceAccountName": "driver",
                "containers": [{"name": "driver", "image": image, "imagePullPolicy": "Never",
                    "command": ["/sbin/tini", "-g", "--", "/opt/fube/kuberic-kind"],
                    "args": arguments, "env": [
                        {"name": "POD_NAMESPACE", "valueFrom": {"fieldRef": {"fieldPath": "metadata.namespace"}}},
                        {"name": "POD_IP", "valueFrom": {"fieldRef": {"fieldPath": "status.podIP"}}},
                        {"name": "KUBERIC_TEST_IMAGE", "value": image}
                    ]}]
            }
         }}}
    ]});
    if !scripted {
        let mut installation = kuberic_operator::deploy::installation(namespace, image)?;
        if scenario.retains_voter_pod() {
            // Retain the failed Pod and crash evidence until the original operator is gone.
            let role = installation["items"]
                .as_array_mut()
                .context("installation")?
                .iter_mut()
                .find(|item| item["kind"] == "Role")
                .context("operator role")?;
            withhold_pod_deletion(&mut role["rules"])?;
        }
        let deployment = installation["items"]
            .as_array_mut()
            .context("installation")?
            .iter_mut()
            .find(|item| item["kind"] == "Deployment")
            .context("missing operator")?;
        if scenario.repairs_pair() {
            if scenario == Scenario::FirstPromotionFmRestart {
                deployment["spec"]["template"]["spec"]["containers"][0]["env"]
                    .as_array_mut()
                    .context("operator environment")?
                    .push(json!({"name":"KUBERIC_TEST_HOLD_FIRST_PROMOTION","value":"1"}));
            }
            if scenario.unequal_progress() {
                deployment["spec"]["template"]["spec"]["containers"][0]["env"]
                    .as_array_mut()
                    .context("operator environment")?
                    .push(json!({"name":"KUBERIC_TEST_HOLD_REDIRECT","value":"1"}));
            }
            if let Some(cut) = scenario.bootstrap_cut() {
                deployment["spec"]["template"]["spec"]["containers"][0]["env"]
                    .as_array_mut()
                    .context("operator environment")?
                    .push(json!({"name":"KUBERIC_TEST_HOLD_BOOTSTRAP","value":cut}));
            }
            if scenario.first_build() {
                let instance = if matches!(scenario, Scenario::RetryIdle { .. }) {
                    "3"
                } else {
                    "2"
                };
                deployment["spec"]["template"]["spec"]["containers"][0]["env"]
                    .as_array_mut()
                    .context("operator environment")?
                    .push(json!({"name":"KUBERIC_TEST_HOLD_BEFORE_BUILD","value":instance}));
            }
            if let Scenario::RetryIdle { cut, .. } = scenario {
                let env = deployment["spec"]["template"]["spec"]["containers"][0]["env"]
                    .as_array_mut()
                    .context("operator environment")?;
                env.push(json!({"name":"KUBERIC_TEST_IDLE_HOLD","value":cut.argument()}));
                if scenario.retirement_restart() == Some(IdleRestart::BeforeRemove) {
                    env.push(json!({"name":"KUBERIC_TEST_HOLD_BEFORE_REMOVE","value":"1"}));
                }
            }
            deployment["spec"]["template"]["spec"]["containers"][0]["args"] = if scenario
                .retirement_restart()
                .is_some()
            {
                json!([
                    "run",
                    "--experimental-healthy-fm-restart",
                    "--experimental-idle-retirement-restart"
                ])
            } else if scenario.retains_voter_pod() || scenario.voter_cleanup() {
                json!([
                    "run",
                    "--experimental-healthy-fm-restart",
                    if scenario.secondary_first() {
                        "--experimental-removed-secondary-restart"
                    } else {
                        "--experimental-removed-primary-restart"
                    }
                ])
            } else if scenario.holds_repair_commit()
                || scenario.activation_slots().is_some()
                || scenario.recovers_build()
                || scenario.lost_configuration().is_some()
                || scenario.pending_removal()
            {
                json!([
                    "run",
                    "--experimental-healthy-fm-restart",
                    match scenario {
                        Scenario::LostConfigurationReply(cut) => match cut {
                            ConfigurationCut::Removal => "--experimental-pending-removal-restart",
                            ConfigurationCut::Promotion | ConfigurationCut::RedirectedPromotion =>
                                "--experimental-pending-promotion-restart",
                            ConfigurationCut::Admission | ConfigurationCut::PromotedAdmission =>
                                "--experimental-admission-restart",
                        },
                        Scenario::PendingRemovalFmRestart =>
                            "--experimental-pending-removal-restart",
                        Scenario::PendingPromotionFmRestart
                        | Scenario::FirstPromotionFmRestart
                        | Scenario::UndispatchedRedirectFmRestart
                        | Scenario::RedirectedPromotionFmRestart =>
                            "--experimental-pending-promotion-restart",
                        _ if scenario.promotion_barrier().is_some() =>
                            "--experimental-pending-promotion-restart",
                        Scenario::AdmissionFmRestart
                        | Scenario::RetryIdle {
                            restart: IdleRestart::Admission,
                            ..
                        }
                        | Scenario::ActivationFmRestart
                        | Scenario::PromotedActivationFmRestart =>
                            "--experimental-admission-restart",
                        _ => "--experimental-build-restart",
                    }
                ])
            } else if scenario.restarts_fm() {
                json!(["run", "--experimental-healthy-fm-restart"])
            } else {
                json!(["run"])
            };
        }
        resources["items"]
            .as_array_mut()
            .context("scenario resources")?
            .extend(
                installation["items"]
                    .as_array()
                    .context("operator installation")?
                    .iter()
                    .cloned(),
            );
    }
    Ok(resources)
}

fn verify_operator_cleanup(completed: &Value, events: &[Value]) -> Result<()> {
    let errors: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == "reconcile_error" && event["retry_observation"] != true)
        .collect();
    ensure!(
        errors.is_empty(),
        "healthy operator lifecycle reported unexpected errors: {errors:?}"
    );
    let cohort: kuberic_operator::FrozenCohort =
        serde_json::from_value(completed["cohort"].clone())?;
    let event = events
        .iter()
        .find(|event| {
            event["event"] == "lifecycle_complete"
                && event["set_uid"] == completed["set_uid"]
                && event["cohort"] == completed["cohort"]
                && event["native_joined"] == true
                && event["resources_absent"] == true
        })
        .context("operator omitted original native joining and cleanup evidence")?;
    let reports: BTreeMap<String, kuberic_operator::node::Report> =
        serde_json::from_value(event["reports"].clone())?;
    ensure!(
        reports.len() == cohort.bindings.len(),
        "operator omitted original cleanup reports"
    );
    for (node, binding) in cohort.allocation.nodes.iter().zip(&cohort.bindings) {
        let report = reports
            .get(&binding.pod_uid)
            .context("missing original Pod cleanup report")?;
        ensure!(
            report.resource_uid == cohort.allocation.resource_uid
                && report.deployment == cohort.allocation.deployment
                && report.pod_uid == binding.pod_uid
                && report.node_id == node.node_id,
            "operator cleanup evidence belongs to another original cohort"
        );
        report.receipt()?;
    }
    Ok(())
}

fn scenario_image(
    preloaded: Option<std::ffi::OsString>,
    prepare: impl FnOnce() -> Result<String>,
) -> Result<String> {
    let Some(image) = preloaded else {
        return prepare();
    };
    let image = image
        .into_string()
        .map_err(|_| anyhow::anyhow!("KUBERIC_KIND_IMAGE is not UTF-8"))?;
    ensure!(
        image
            .strip_prefix("localhost/kuberic-kind:")
            .is_some_and(|tag| tag.len() == 32 && tag.bytes().all(|b| b.is_ascii_hexdigit())),
        "KUBERIC_KIND_IMAGE must be the image tag emitted by build-image"
    );
    Ok(image)
}

pub fn prepare_image(cluster: &Cluster) -> Result<String> {
    cluster.verify()?;
    let image = build_image()?;
    checked(Command::new("kind").args(["load", "docker-image", &image, "--name", &cluster.name]))?;
    Ok(image)
}

pub fn build_image() -> Result<String> {
    let mut artifacts = build(
        "Cargo.toml",
        &[
            ("kuberic-kind-tests", "kuberic-kind"),
            ("kuberic-operator", "kuberic-operator"),
            ("kuberic-operator", "kuberic-node"),
            ("kuberic-node", "kuberic-node-host"),
        ],
    )?;
    artifacts.extend(build(
        "fube/Cargo.toml",
        &[("hosting-local-app", "hosting-local-app")],
    )?);
    let context = tempfile::Builder::new()
        .prefix("kind-image-")
        .tempdir_in(target())?;
    for (binary, target) in [
        ("kuberic-kind", "kuberic-kind"),
        ("kuberic-operator", "kuberic-operator"),
        ("kuberic-node", "kuberic-node"),
        ("kuberic-node-host", "kuberic-node-host"),
    ] {
        fs::copy(
            artifacts.get(binary).context("missing image executable")?,
            context.path().join(target),
        )?;
    }
    let package = context.path().join("package/LocalService/Code");
    fs::create_dir_all(&package)?;
    fs::copy(
        artifacts
            .get("hosting-local-app")
            .context("missing sample application")?,
        package.join("hosting-local-app"),
    )?;
    for relative in [
        "ApplicationManifest.xml",
        "LocalService/ServiceManifest.xml",
    ] {
        fs::copy(
            root()
                .join("fube/crates/samples/hosting-local-app/pkg-stateful")
                .join(relative),
            context.path().join("package").join(relative),
        )?;
    }
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let base = format!("localhost/kuberic-operator:{tag}");
    checked(
        Command::new("docker")
            .args(["build", "--tag", &base, "--file"])
            .arg(root().join("kuberic-operator/deploy/Dockerfile"))
            .arg(context.path()),
    )?;
    let image = format!("localhost/kuberic-kind:{tag}");
    checked(
        Command::new("docker")
            .args([
                "build",
                "--tag",
                &image,
                "--build-arg",
                &format!("OPERATOR_IMAGE={base}"),
                "--file",
            ])
            .arg(root().join("kuberic-kind-tests/deploy/Dockerfile"))
            .arg(context.path()),
    )?;
    eprintln!("KinD qualification images: {base}, {image}");
    Ok(image)
}

fn build(manifest: &str, targets: &[(&str, &str)]) -> Result<BTreeMap<String, PathBuf>> {
    let mut command = Command::new(env!("CARGO"));
    command
        .current_dir(root())
        .args(["build", "--locked", "--manifest-path"])
        .arg(root().join(manifest))
        .args([
            "--bins",
            "--message-format=json-render-diagnostics",
            "--target-dir",
        ])
        .arg(target().join("kind-fixtures"))
        .env("CARGO_PROFILE_DEV_DEBUG", "0")
        .env("CARGO_INCREMENTAL", "0")
        .stderr(Stdio::inherit());
    let mut packages = std::collections::BTreeSet::new();
    if manifest == "Cargo.toml" {
        command.args([
            "--features",
            "kuberic-node/kind-faults,kuberic-operator/kind-faults",
        ]);
    }
    for (package, _) in targets {
        if packages.insert(*package) {
            command.args(["-p", package]);
        }
    }
    let output = checked(&mut command)?;
    let mut artifacts = BTreeMap::new();
    for line in output
        .stdout
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let message: Value = serde_json::from_slice(line)?;
        if message["reason"] == "compiler-artifact" {
            if let (Some(name), Some(path)) = (
                message["target"]["name"].as_str(),
                message["executable"].as_str(),
            ) {
                artifacts.insert(name.to_owned(), PathBuf::from(path).canonicalize()?);
            }
        }
    }
    for (_, binary) in targets {
        ensure!(artifacts.contains_key(*binary), "Cargo omitted {binary}");
    }
    Ok(artifacts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preloaded_image_skips_local_setup_and_never_falls_back_on_invalid_input() {
        let image = "localhost/kuberic-kind:0123456789abcdef0123456789abcdef";
        let unexpected = || panic!("shard attempted local setup");
        assert_eq!(
            scenario_image(Some(image.into()), unexpected).unwrap(),
            image
        );
        for invalid in ["", "localhost/kuberic-kind:latest", "other/image:tag"] {
            assert!(scenario_image(Some(invalid.into()), unexpected).is_err());
        }
        assert_eq!(scenario_image(None, || Ok(image.into())).unwrap(), image);
    }

    #[test]
    fn refuses_shared_or_ambiguous_cluster_targets() {
        let valid = Cluster {
            name: "kuberic-kind-test".into(),
            context: "kind-kuberic-kind-test".into(),
            kubeconfig: root().join("target/kind/test.kubeconfig"),
        };
        valid.validate().unwrap();
        for name in [
            "kind",
            "shared",
            "kuberic-test/other",
            "kuberic-test\n",
            "kuberic-test-",
        ] {
            let mut changed = valid.clone();
            changed.name = name.into();
            changed.context = format!("kind-{name}");
            assert!(changed.validate().is_err());
        }
        for path in ["relative", "/tmp/a:/tmp/b", "/tmp/../config"] {
            let mut changed = valid.clone();
            changed.kubeconfig = path.into();
            assert!(changed.validate().is_err());
        }
        let mut changed = valid.clone();
        changed.kubeconfig = Path::new(&std::env::var("HOME").unwrap()).join(".kube/config");
        assert!(changed.validate().is_err());
        changed = valid;
        changed.context = "kind-somebody-else".into();
        assert!(changed.validate().is_err());
    }
}
