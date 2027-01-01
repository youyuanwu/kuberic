use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::OnceLock,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use kube::{CustomResourceExt, ResourceExt};
use serde_json::{json, Value};

use crate::{driver::Barrier, CatchupCut, ConfigurationCut, IdleCut, PeerCut, Scenario};

#[derive(Clone, Debug)]
pub struct Cluster {
    name: String,
    context: String,
    kubeconfig: PathBuf,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum RestartMode {
    Configured,
    EarlyActivation,
    Logical,
    LogicalDuringCopy,
}

impl RestartMode {
    fn logical(self) -> bool {
        matches!(self, Self::Logical | Self::LogicalDuringCopy)
    }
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
        self.run_scenario(scenario, RestartMode::Configured)
    }

    pub fn early_activation_reply(&self) -> Result<()> {
        self.run_scenario(Scenario::ActivationFmRestart, RestartMode::EarlyActivation)
    }

    pub fn logical_scenario(&self, scenario: Scenario) -> Result<()> {
        ensure!(
            scenario.disposable_pairs(),
            "logical FM requires disposable pairs"
        );
        self.run_scenario(scenario, RestartMode::Logical)
    }

    pub fn logical_during_copy(&self) -> Result<()> {
        self.run_scenario(
            Scenario::LostBuildReplyFmRestart,
            RestartMode::LogicalDuringCopy,
        )
    }

    fn run_scenario(&self, scenario: Scenario, mode: RestartMode) -> Result<()> {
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
        let resources =
            scenario_resources(&namespace, &self.name, image, scenario, mode.logical())?;
        let result = (|| {
            if scenario.holds_repair_commit() {
                self.hold_repair_commit(&namespace, scenario)?;
            }
            self.apply(&resources)?;
            self.wait_for_scenario(&namespace, scenario, mode)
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
        if scenario.expects_refusal(mode.logical()) || scenario == Scenario::ReplacementLoss {
            // A blocked set cannot certify teardown. Keep its finalizers intact
            // until the owner deletes this disposable qualification cluster.
            eprintln!("Blocked repair namespace retained until cluster deletion: {namespace}");
            return Ok(());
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
        // Reject only the first owner's selected intent or membership CAS.
        let cut = if scenario == Scenario::PendingPromotionFmRestart {
            "object.status.configurationEpoch == 8589934595 && size(object.status.nativeAuthority.members) == 2"
        } else if scenario == Scenario::PendingRemovalFmRestart {
            "object.status.configurationEpoch == 4294967299 && size(object.status.nativeAuthority.members) == 2"
        } else if scenario == Scenario::BuildFmRestart {
            "has(object.status.nativeAuthority.accepted) && object.status.nativeAuthority.accepted != null && object.status.nativeAuthority.accepted.kind == 'admitRepair'"
        } else {
            "object.status.configurationEpoch == 8589934596"
        };
        self.apply(&json!({
            "apiVersion":"admissionregistration.k8s.io/v1", "kind":"ValidatingAdmissionPolicy",
            "metadata":{"name":namespace},
            "spec":{
                "failurePolicy":"Fail",
                "matchConstraints":{"resourceRules":[{
                    "apiGroups":["operator.kuberic.io"],"apiVersions":["v1alpha2"],
                    "operations":["UPDATE"],"resources":["kubericsets/status"]
                }]},
                "matchConditions":[{"name":"test-set","expression":format!("request.namespace == '{namespace}' && request.name == 'sample'")}],
                "validations":[{
                    "expression":format!("!(has(object.status.configurationEpoch) && object.status.nativeAuthority.owner.generation == 1 && {cut})"),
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

    fn verify_node_access(&self, namespace: &str, event: &Value) -> Result<()> {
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
        self.apply(&json!({"apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {"name": "node-access-proven", "namespace": namespace},
            "data": {"setUid": cohort.allocation.resource_uid}}))
    }

    fn wait_for_scenario(
        &self,
        namespace: &str,
        scenario: Scenario,
        mode: RestartMode,
    ) -> Result<()> {
        let early_reply = mode == RestartMode::EarlyActivation;
        let logical = mode.logical();
        let application_fault = scenario.disposable_pairs()
            || matches!(
                scenario,
                Scenario::PrimaryAppFailover
                    | Scenario::SecondaryAppRepair
                    | Scenario::CopyHeldSecondaryRepair
                    | Scenario::Switchover
            );
        let deadline = Instant::now() + Duration::from_secs(600);
        let mut original_operator = None;
        let mut faults = BTreeMap::<u64, Value>::new();
        let mut restored = std::collections::BTreeSet::new();
        let mut copy_released = false;
        let mut held_promotion_reply = None;
        let mut election_retries = None;
        let mut idle_crash = None;
        let mut role_released = false;
        let mut node_access_verified = false;
        let mut restart = None;
        let mut recovered = false;
        let missing = scenario.removed_slot();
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
                        if matches!(
                            scenario,
                            Scenario::ReplacementLoss | Scenario::RetryIdle { .. }
                        ) && event["event"] == "idle_bound"
                            && idle_crash.is_none()
                        {
                            let cohort: kuberic_operator::FrozenCohort =
                                serde_json::from_value(event["cohort"].clone())?;
                            let victim = usize::from(!scenario.secondary_first());
                            let primary = 1 - victim;
                            let copy = matches!(
                                scenario,
                                Scenario::ReplacementLoss
                                    | Scenario::RetryIdle {
                                        cut: IdleCut::Copy,
                                        ..
                                    }
                            );
                            let status = if copy {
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
                                check_copy_build(&cohort, &report, CopyStage::Held)?;
                                report["status"].clone()
                            } else {
                                let Scenario::RetryIdle { cut, .. } = scenario else {
                                    unreachable!()
                                };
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
                                self.inspect_survivor(namespace, &cohort, primary)?
                            };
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
                            // Do not turn the injected Idle loss into a second
                            // failure by timing out the Primary's copy callback.
                            let until = Instant::now() + Duration::from_secs(5);
                            if copy {
                                loop {
                                    let current = self
                                        .copy_barrier(namespace, &cohort, primary, false, false)?;
                                    if current["retired"] == "cancelled" {
                                        break;
                                    }
                                    if scenario == Scenario::ReplacementLoss
                                        && current["status"]["fm_connected"] == false
                                    {
                                        self.copy_barrier(
                                            namespace, &cohort, primary, false, true,
                                        )?;
                                        break;
                                    }
                                    ensure!(
                                        Instant::now() < until,
                                        "copy did not retire after Idle loss: {current}"
                                    );
                                    std::thread::sleep(Duration::from_millis(20));
                                }
                            }
                            copy_released = true;
                            idle_crash = Some((cohort, crash, status["application_pid"].clone()));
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
                            check_copy_build(&cohort, &report, CopyStage::Held)?;
                            let (target, barrier) = if let Some(cut) = scenario.lost_configuration()
                            {
                                (primary, Barrier::ConfigurationReplay(cut))
                            } else if scenario.late_admission_slots().is_some() {
                                (primary, Barrier::Admission)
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
                            if logical {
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
                            if scenario.holds_repair_commit()
                                && !self
                                    .kubectl(&[
                                        "-n",
                                        namespace,
                                        "logs",
                                        "deployment/kuberic-operator",
                                    ])?
                                    .contains("kuberic admission commit held")
                            {
                                continue;
                            }
                            let cohort: kuberic_operator::FrozenCohort =
                                serde_json::from_value(event["cohort"].clone())?;
                            ensure!(
                                cohort.allocation.spec.logical_fm == logical,
                                "unexpected FM profile"
                            );
                            if let Some(primary) = scenario.final_update_primary() {
                                let removal = scenario == Scenario::LateRemovalFmRestart;
                                let report = self.repair_barrier(
                                    namespace,
                                    &cohort,
                                    primary,
                                    false,
                                    false,
                                    if removal {
                                        Barrier::Removal
                                    } else {
                                        Barrier::Admission
                                    },
                                )?;
                                if report["held"] != true
                                    || report["status"]["local_configuration_stage"] != "End"
                                {
                                    continue;
                                }
                                ensure!(
                                    removal || copy_released,
                                    "missed final configuration callback: {report}"
                                );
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
                                    barrier.promotion_slot(),
                                    false,
                                    false,
                                    barrier,
                                )?;
                                if report["held"] != true {
                                    continue;
                                }
                                if logical && matches!(barrier, Barrier::PeerReply(_)) {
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
                            if scenario == Scenario::ActiveCopyFmRestart || lost_build {
                                let report =
                                    self.copy_barrier(namespace, &cohort, 1, false, false)?;
                                if report["held"] != true {
                                    continue;
                                }
                                check_copy_build(&cohort, &report, CopyStage::Held)?;
                            }
                            let held_reply =
                                logical && (lost_build || scenario.lost_configuration().is_some());
                            let lost_reply =
                                !logical && (lost_build || scenario.lost_configuration().is_some());
                            // Do not serialize independent Pod inspections and operator
                            // verification inside the application's copy callback.
                            let (operator, pid) = std::thread::scope(|scope| -> Result<_> {
                                let owner = scope.spawn(|| self.operator_process(namespace));
                                if !lost_reply {
                                    restart =
                                        Some(self.pair_processes(namespace, &cohort, 1, scenario)?);
                                }
                                owner.join().expect("operator inspection panicked")
                            })?;
                            ensure!(
                                original_operator
                                    .as_ref()
                                    .is_none_or(|uid| uid == &operator)
                                    && restored.len()
                                        == usize::from(scenario.restart_after_repair()),
                                "unexpected operator or repair count at restart"
                            );
                            original_operator = Some(operator);
                            let cmd =
                                ["-n", namespace, "exec", "deployment/kuberic-operator", "--"];
                            let before = if lost_reply {
                                self.kubectl(&[&cmd[..], &["/bin/kill", "-STOP", &pid]].concat())?;
                                Some(self.finish_without_fm(namespace, &cohort, &pid, scenario))
                            } else {
                                None
                            };
                            // Never leave the operator stopped on a failed observation.
                            self.kubectl(&[&cmd[..], &["/bin/kill", "-KILL", &pid]].concat())?;
                            if mode == RestartMode::LogicalDuringCopy {
                                let report = self.repair_barrier(
                                    namespace,
                                    &cohort,
                                    1,
                                    false,
                                    true,
                                    Barrier::NegotiatingCopy,
                                )?;
                                check_copy_build(&cohort, &report, CopyStage::Held)?;
                                ensure!(
                                    report["status"]["logical_route"] == "Negotiating"
                                        && report["status"]["generations"]["send"] == 1,
                                    "copy released outside generation-one negotiation: {report}"
                                );
                                copy_released = true;
                            } else if held_reply {
                                let (slot, barrier) = scenario
                                    .lost_configuration()
                                    .map_or((1, Barrier::BuildReplay), |cut| {
                                        (cut.primary(), Barrier::ConfigurationReplay(cut))
                                    });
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
                            if let Some(before) = before {
                                restart = Some(before?);
                                copy_released |= lost_build;
                                role_released |= scenario.lost_configuration().is_some();
                            }
                            if early_reply {
                                let (fresh, primary) = scenario.activation_slots().unwrap();
                                let until = Instant::now() + Duration::from_secs(5);
                                loop {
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
                                        status["fm_instance"] == 1 && Instant::now() < until,
                                        "missed the predecessor activation drain: {status}"
                                    );
                                    if status["fm_connected"] == false
                                        && status["fm_quiescent"] == true
                                    {
                                        break;
                                    }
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
                            }
                            if missing.is_some() && !scenario.pending_removal() {
                                self.apply(&json!({
                                    "apiVersion":"rbac.authorization.k8s.io/v1", "kind":"Role",
                                    "metadata":{"namespace":namespace,"name":"kuberic-operator"},
                                    "rules":kuberic_operator::deploy::role_rules()
                                }))?;
                            }
                        } else if event["event"] == "configuration_release_ready" && !role_released
                        {
                            let primary = scenario
                                .final_update_primary()
                                .context("unexpected configuration release")?;
                            let (barrier, reason) = if scenario == Scenario::LateRemovalFmRestart {
                                (Barrier::Removal, "missing completed configuration")
                            } else {
                                (
                                    Barrier::Admission,
                                    "not the retained single-Secondary activation",
                                )
                            };
                            let cohort = serde_json::from_value(event["cohort"].clone())?;
                            ensure!(
                                restart.is_some()
                                    && original_operator.as_ref()
                                        == Some(&self.operator_uid(namespace, 1)?),
                                "configuration release preceded operator restart"
                            );
                            let report = self.repair_barrier(
                                namespace, &cohort, primary, false, false, barrier,
                            )?;
                            if report["status"]["fm_connected"] != false
                                || report["status"]["control_error"] != reason
                            {
                                continue;
                            }
                            self.repair_barrier(namespace, &cohort, primary, false, true, barrier)?;
                            role_released = true;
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
                            let slot = barrier.promotion_slot();
                            let report = self
                                .repair_barrier(namespace, &cohort, slot, false, false, barrier)?;
                            if logical {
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
                            } else if report["status"]["fm_connected"] != false
                                || (!matches!(barrier, Barrier::PeerReply(_))
                                    && report["status"]["control_error"]
                                        != "unresolved or conflicting Primary transition")
                            {
                                continue;
                            }
                            self.repair_barrier(namespace, &cohort, slot, false, true, barrier)?;
                            role_released = true;
                        } else if scenario == Scenario::ActiveCopyFmRestart
                            && event["event"] == "copy_release_ready"
                            && !copy_released
                        {
                            let cohort = serde_json::from_value(event["cohort"].clone())?;
                            ensure!(
                                restart.is_some()
                                    && original_operator.as_ref()
                                        == Some(&self.operator_uid(namespace, 1)?),
                                "copy release preceded operator restart"
                            );
                            let report = self.copy_barrier(namespace, &cohort, 1, false, false)?;
                            check_copy_build(&cohort, &report, CopyStage::Held)?;
                            self.copy_barrier(namespace, &cohort, 1, false, true)?;
                            copy_released = true;
                        } else if scenario.restarts_fm()
                            && event["event"] == "restart_complete"
                            && !recovered
                        {
                            let cohort = serde_json::from_value(event["cohort"].clone())?;
                            let after = self.pair_processes(namespace, &cohort, 2, scenario)?;
                            if let Scenario::CatchupFmRestart(cut) = scenario {
                                let report = self.repair_barrier(
                                    namespace,
                                    &cohort,
                                    0,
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
                            if scenario == Scenario::LostBuildReplyFmRestart && !logical {
                                let report = self.repair_barrier(
                                    namespace,
                                    &cohort,
                                    1,
                                    false,
                                    false,
                                    Barrier::BuildReplay,
                                )?;
                                ensure!(
                                    copy_released && report["armed"] == true,
                                    "replay repeated the original copy: {report}"
                                );
                            }
                            if early_reply {
                                let (_, primary) = scenario.activation_slots().unwrap();
                                let report = self.repair_barrier(
                                    namespace,
                                    &cohort,
                                    primary,
                                    false,
                                    false,
                                    Barrier::Activation,
                                )?;
                                ensure!(
                                    report["status"]["early_activation_held"] == true,
                                    "successor did not take ownership of the early reply: {report}"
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
                            self.verify_node_access(namespace, &event)?;
                            node_access_verified = true;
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
                        } else if event["event"] == "repair_complete"
                            || event["event"] == "repair_inspection_ready"
                        {
                            let cycle = event["cycle"].as_u64().context("repair cycle")?;
                            if !restored.contains(&cycle) {
                                ensure!(
                                    original_operator.as_ref()
                                        == Some(
                                            &self.operator_uid(namespace, u64::from(recovered))?
                                        ),
                                    "repair changed the original operator"
                                );
                                if scenario == Scenario::CopyHeldSecondaryRepair
                                    && cycle == 0
                                    && !copy_released
                                {
                                    if !self.release_held_copy(
                                        namespace,
                                        &event,
                                        faults
                                            .get(&cycle)
                                            .context("copy barrier has no original fault")?,
                                    )? {
                                        continue;
                                    }
                                    copy_released = true;
                                }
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
                    Scenario::ActiveCopyFmRestart
                        | Scenario::LostBuildReplyFmRestart
                        | Scenario::ReplacementLoss
                        | Scenario::RetryIdle { .. }
                ) && !copy_released)
                    || ((scenario.held_copy_slots().is_some()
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
            ensure!(idle_crash.is_some(), "missing replacement crash");
        }
        if scenario == Scenario::ReplacementLoss {
            let (cohort, crash, primary_pid) = idle_crash.context("missing Idle crash")?;
            let encoded = serde_json::to_value(&cohort)?;
            ensure!(
                node_access_verified
                    && faults.len() == 1
                    && copy_released
                    && original_operator.as_ref() == Some(&self.operator_uid(namespace, 0)?)
                    && events
                        .iter()
                        .any(|e| e["event"] == "replacement_loss_blocked"
                            && e["set_uid"] == cohort.allocation.resource_uid
                            && e["cohort"] == encoded),
                "replacement loss skipped the original fault or changed ownership"
            );
            let pod = &cohort.allocation.nodes[0].pod_name;
            self.kubectl(&[
                "-n",
                namespace,
                "wait",
                "--for=jsonpath={.status.phase}=Failed",
                "pod",
                pod,
                "--timeout=30s",
            ])?;
            let failed = self.retained_pair(namespace, &cohort, 0)?;
            let termination = failed
                .status
                .as_ref()
                .and_then(|s| s.container_statuses.as_ref())
                .and_then(|cs| cs.first())
                .filter(|c| c.restart_count == 0)
                .and_then(|c| c.state.as_ref()?.terminated.as_ref())
                .context("missing replacement termination")?;
            let proof: Value = serde_json::from_str(
                termination
                    .message
                    .as_deref()
                    .context("missing crash report")?,
            )?;
            ensure!(
                termination.exit_code == 1
                    && proof["pod_uid"] == crash["pod_uid"]
                    && proof["resource_uid"] == crash["set_uid"]
                    && proof["application_pid"] == crash["application_pid"]
                    && proof["placement"] == serde_json::to_value(&cohort.fm_config()?.nodes[0])?,
                "wrong replacement crash evidence: {proof}"
            );
            // Observe beyond the data engine's eight-second callback budget.
            std::thread::sleep(Duration::from_secs(9));
            let report = self.copy_barrier(namespace, &cohort, 1, false, false)?;
            ensure!(
                report["retired"].is_string()
                    && report["status"]["application_pid"] == primary_pid
                    && report["status"]["replica_epoch"]["configuration"] == 0x1_0000_0003_i64,
                "original Primary did not survive the interrupted copy: {report}"
            );
            self.original_pod(namespace, &cohort, 2)?;
            let set: kuberic_operator::KubericSet = serde_json::from_str(&self.kubectl(&[
                "-n",
                namespace,
                "get",
                "kubericset",
                &cohort.allocation.resource_name,
                "-o",
                "json",
            ])?)?;
            let receipt = set
                .status
                .as_ref()
                .and_then(|s| s.failed_replacement.as_ref())
                .context("failed Idle exit was not retained")?;
            ensure!(
                receipt.binding == cohort.bindings[0]
                    && receipt.removal_epoch == 0x1_0000_0003
                    && Some(&receipt.container_id) == termination.container_id.as_ref()
                    && proof["host_pid"] == receipt.host_pid
                    && proof["application_pid"] == receipt.application_pid
                    && events.iter().any(|e| e["event"] == "replacement_loss_blocked"
                        && e["failed_replacement"] == json!(receipt)),
                "failed Idle receipt changed or differs from the terminated supervisor: {receipt:?}"
            );
            ensure!(
                set.status.as_ref().is_some_and(|s| s.phase
                    == kuberic_operator::ControllerPhase::Blocked
                    && s.cohort().as_ref() == Some(&cohort)
                    && s.service_endpoint.is_none()
                    && s.native_authority
                        .as_ref()
                        .is_some_and(|a| a.accepted.is_none() && a.members.len() == 2)),
                "repair advanced after the replacement exit"
            );
            return Ok(());
        }
        if scenario.expects_refusal(logical) {
            let promotion = scenario.promotion_barrier().is_some();
            let admission = scenario.late_admission_slots().is_some();
            let expected = if promotion {
                "promotion_restart_blocked"
            } else if scenario == Scenario::LateRemovalFmRestart {
                "removal_restart_blocked"
            } else if admission {
                "admission_restart_blocked"
            } else {
                "copy_restart_blocked"
            };
            let blocked = events
                .iter()
                .find(|e| e["event"] == expected)
                .context("driver did not prove blocked recovery")?;
            let cohort: kuberic_operator::FrozenCohort =
                serde_json::from_value(blocked["cohort"].clone())?;
            ensure!(
                node_access_verified
                    && faults.len() == 1
                    && (if admission {
                        role_released && copy_released
                    } else if missing.is_some() {
                        role_released
                    } else {
                        copy_released
                    })
                    && blocked["set_uid"] == cohort.allocation.resource_uid
                    && original_operator.as_ref() == Some(&self.operator_uid(namespace, 1)?)
                    && restart.as_ref()
                        == Some(&self.pair_processes(namespace, &cohort, 2, scenario)?),
                "blocked recovery changed original processes or skipped the repair fault"
            );
            if admission {
                return Ok(());
            }
            if let Some(slot) = missing {
                self.retained_pair(namespace, &cohort, slot)?;
                if let Scenario::CatchupFmRestart(cut) = scenario {
                    let report = self.repair_barrier(
                        namespace,
                        &cohort,
                        0,
                        false,
                        false,
                        Barrier::Catchup(cut),
                    )?;
                    ensure!(
                        report["held"] == false
                            && (cut != CatchupCut::Install || report["installed"] == true),
                        "catch-up did not finish after release: {report}"
                    );
                }
                return Ok(());
            }
            let report = self.copy_barrier(namespace, &cohort, 1, false, false)?;
            check_copy_build(&cohort, &report, CopyStage::Unsent)?;
            eprintln!("{report}");
            return Ok(());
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
            !(scenario == Scenario::NodeAuthority || scenario.disposable_pairs())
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
                && ((scenario.activation_slots().is_none()
                    && scenario.promotion_barrier().is_none()
                    && scenario.lost_configuration().is_none())
                    || role_released),
            "missing FM restart evidence"
        );
        if application_fault {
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
                events.iter().any(|event| event["event"]
                    == if scenario != Scenario::PrimaryAppFailover && !scenario.disposable_pairs() {
                        "secondary_app_repair"
                    } else {
                        "primary_app_failover"
                    }
                    && event["set_uid"] == completed["set_uid"]
                    && event["cohort"] == completed["cohort"]
                    && event["data_preserved"] == true
                    && event["writes_continued"] == true
                    && if scenario.disposable_pairs() {
                        event["pair_replaced"] == true
                    } else {
                        event["original_nodes_unchanged"] == true
                    }),
                "successful driver omitted actual application-crash repair evidence"
            );
            ensure!(
                scenario != Scenario::CopyHeldSecondaryRepair || copy_released,
                "copy barrier was not verified before native restoration"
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
                                && event["cohort"] == completed["cohort"]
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
        let missing = scenario.removed_slot();
        let build = scenario.replays_build();
        let logical = cohort.allocation.spec.logical_fm;
        let held = scenario
            .lost_configuration()
            .filter(|_| logical && generation == 1);
        let snapshots = std::thread::scope(|scope| {
            let inspections: Vec<_> = (0..cohort.allocation.nodes.len())
                .filter(|&index| missing != Some(index))
                .map(|index| {
                    scope.spawn(move || {
                        let mut status = self.inspect_survivor(namespace, cohort, index)?;
                        if generation == 1
                            && !logical
                            && scenario
                                .activation_slots()
                                .is_some_and(|(_, primary)| index == primary)
                        {
                            // The held role callback can precede the survivor ACK
                            // and the drain of an earlier Activate retry.
                            let until = Instant::now() + Duration::from_secs(5);
                            while status["activation_acks"] != 1 || status["fm_quiescent"] != true {
                                ensure!(
                                    Instant::now() < until && status["fm_connected"] == true,
                                    "Primary did not drain before activation restart: {status}"
                                );
                                std::thread::sleep(Duration::from_millis(50));
                                status = self.inspect_survivor(namespace, cohort, index)?;
                            }
                        }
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
            if logical {
                ensure!(
                    status["logical_route"] == "Active",
                    "logical owner not active: {status}"
                );
            }
            if scenario.expects_refusal(logical) {
                let expected = match scenario {
                    Scenario::ActiveCopyFmRestart if index == 1 => Some("build"),
                    Scenario::LatePromotionFmRestart if index == 0 => Some("promotion"),
                    _ if scenario.final_update_primary() == Some(index) => Some("configuration"),
                    _ => None,
                };
                let reply = &status["offline_reply"];
                if let Some(kind) = expected.filter(|_| generation == 2) {
                    let pending = &status["control_pending"];
                    let effects = pending["effect_receipts"]
                        .as_u64()
                        .context("missing effect receipt count")?;
                    let commands = pending["command_receipts"]
                        .as_u64()
                        .context("missing command receipt count")?;
                    ensure!(
                        pending["fm_replies"] == 1
                            && pending["in_flight"] == false
                            && pending["uncertain"] == 0
                            && status["fm_instance"] == cohort.allocation.fm.instance
                            && status["generations"]["send"] == cohort.allocation.fm.generation
                            && status["generations"]["receive"] == cohort.allocation.fm.generation
                            && status["fm_connected"] == false
                            && status["fm_quiescent"] == false,
                        "missing blocked predecessor {kind} reply: {status}"
                    );
                    // The exact typed result is checked independently below (or by
                    // check_copy_build). A blocked FIFO can hide further receipts.
                    if effects != 0 || commands != 0 || pending["offline_reply_suppressed"] == true
                    {
                        ensure!(
                            reply.is_null(),
                            "ambiguous offline {kind} evidence: {status}"
                        );
                        eprintln!(
                            "{}: suppressed offline {kind} evidence: {pending}",
                            scenario.name()
                        );
                    } else {
                        ensure!(
                            reply["kind"] == kind
                                && reply["fm_instance"] == cohort.allocation.fm.instance
                                && reply["generation"] == cohort.allocation.fm.generation
                                && reply["epoch"] == status["replica_epoch"]
                                && reply["operation"].is_u64(),
                            "missing matching offline {kind} result: {status}"
                        );
                        eprintln!("{}: {reply}", scenario.name());
                    }
                } else {
                    ensure!(
                        reply.is_null(),
                        "unexpected offline reply at slot {index}: {reply}"
                    );
                }
            }
            if let Some(primary) = scenario.final_update_primary() {
                let leader = index == primary;
                let placement = &cohort.fm_config()?.nodes[index];
                let fresh = scenario.late_admission_slots().map(|(slot, _)| slot);
                let members = if fresh.is_some() { 3 } else { 2 };
                let epoch = if fresh.is_none() {
                    0x1_0000_0003_i64
                } else if primary == 1 {
                    0x1_0000_0004_i64
                } else {
                    0x2_0000_0004_i64
                };
                ensure!(
                    status["replica_epoch"]["configuration"] == epoch
                        && status["replica_role"] == if leader { 4 } else { 3 }
                        && status["replica_id"] == placement.replica_id
                        && status["replica_instance"] == placement.replica_instance
                        && placement.identity.instance == if Some(index) == fresh { 2 } else { 1 }
                        && status["local_configuration_stage"]
                            == if leader && generation == 1 {
                                "End"
                            } else {
                                "Complete"
                            }
                        && status["configuration_members"] == members
                        && status["fm_instance"] == 1
                        && status["generations"]["send"] == 1
                        && status["generations"]["receive"] == 1
                        && status["generations"]["pending_uploads"] == 0
                        && status["fm_connected"] == (generation == 1)
                        && status["host_replacement_count"] == 0
                        && status["peers_connected"] == members - 1
                        && (fresh.is_some() || status["primary_swap_stage"].is_null())
                        && status["activation_replays"] == 0
                        && status["activate_submissions"].is_u64()
                        && status["get_lsn_submissions"].is_u64()
                        && status["add_replica_submissions"].is_u64()
                        && if leader {
                            status["activation_acks"] == members - 1
                                && status["service_endpoint"]
                                    == format!(
                                        "{}:{}",
                                        cohort.bindings[primary].ip,
                                        cohort.allocation.spec.client_port
                                    )
                                && (primary == 1
                                    || (status["primary_swap_stage"] == "Complete"
                                        && status["failover_progress"].is_object()))
                                && status["queued_configuration_replies"] == generation - 1
                                && (generation == 1 || status["fm_quiescent"] == false)
                        } else {
                            status["last_activate_generation"] == 1
                        },
                    "unexpected interrupted configuration at slot {index}: {status}"
                );
                processes.push(json!([
                    status["application_pid"],
                    status["runtime_root"],
                    status["replica_id"],
                    status["replica_instance"],
                    status["service_endpoint"],
                    status["replication_endpoint"],
                    status["get_lsn_submissions"],
                    status["activate_submissions"],
                    status["add_replica_submissions"],
                    status["failover_progress"]
                ]));
                continue;
            }
            if let Some(barrier) = scenario.promotion_barrier() {
                let candidate = index == 0;
                let late = barrier == Barrier::CurrentConfiguration;
                if logical {
                    // A candidate waiting for a held GetLSNReply can retry the
                    // same query. Count only deliveries not matched by the RA.
                    let mut queries = status["get_lsn_submissions"]
                        .as_u64()
                        .context("missing election query count")?;
                    if !candidate && barrier == Barrier::PeerReply(PeerCut::Election) {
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
                        status["logical_replays"] == u64::from(candidate && generation == 2)
                            && status["build_callbacks"] == u64::from(candidate && generation == 2),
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
                                && status["replica_epoch"]["configuration"] == 0x2_0000_0004_i64
                                && status["local_configuration_complete"] == true
                                && status["configuration_members"] == 3
                                && status["replica_role"] == if candidate { 4 } else { 3 }
                                && status["primary_swap_stage"] == "Complete"
                                && (!candidate
                                    || (status["failover_progress"]
                                        == json!({"local":1,"remote":[1]})
                                        && status["failover_activation_acks"] == 1
                                        && status["service_endpoint"]
                                            == format!(
                                                "{}:{}",
                                                cohort.bindings[0].ip,
                                                cohort.allocation.spec.client_port
                                            ))),
                            "incomplete logical promotion or readmission: {status}"
                        );
                        continue;
                    }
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
                        && (logical || status["add_replica_submissions"].is_u64())
                        && status["activate_submissions"].is_u64()
                        && status["replica_epoch"]["configuration"] == 0x2_0000_0003_i64,
                    "unexpected promotion session at slot {index}: {status}"
                );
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
                        status["configuration_replays"] == 0
                            && status["activation_replays"] == 0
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
                                        progress["remote"] == json!([1])
                                            && status["service_endpoint"]
                                                == format!(
                                                    "{}:{}",
                                                    cohort.bindings[0].ip,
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
                    if !logical {
                        processes.push(reply.clone());
                    }
                } else {
                    ensure!(
                        if candidate {
                            status["replica_role"] == 4
                                && status["failover_progress"]["local"]
                                    .as_i64()
                                    .is_some_and(|n| n >= 0)
                                && status["failover_progress"]["remote"]
                                    .as_array()
                                    .is_some_and(|lsns| {
                                        lsns.len() == 1 && lsns[0].as_i64().is_some_and(|n| n >= 0)
                                    })
                                && if late {
                                    status["primary_swap_stage"]
                                        == if generation == 1 { "End" } else { "Complete" }
                                        && status["failover_activation_acks"] == 1
                                        && status["queued_failover_replies"] == generation - 1
                                        && (generation == 1 || status["fm_quiescent"] == false)
                                        && status["service_endpoint"]
                                            == format!(
                                                "{}:{}",
                                                cohort.bindings[index].ip,
                                                cohort.allocation.spec.client_port
                                            )
                                } else if generation == 1 {
                                    status["primary_swap_stage"] == "Catchup"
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
                                    status["primary_swap_stage"] == "Deactivate"
                                        && status["control_error"]
                                            == "unresolved or conflicting Primary transition"
                                        && status["service_endpoint"]
                                            == format!(
                                                "{}:{}",
                                                cohort.bindings[index].ip,
                                                cohort.allocation.spec.client_port
                                            )
                                }
                        } else {
                            status["replica_role"] == 3
                                && if late {
                                    status["primary_swap_stage"] == "Complete"
                                        && status["last_activate_generation"] == 1
                                } else {
                                    status["primary_swap_stage"].is_null()
                                        && (generation == 1
                                            || status["control_error"]
                                                == "stale completed configuration")
                                }
                                && status["get_lsn_submissions"]
                                    .as_u64()
                                    .is_some_and(|n| n > 0)
                        },
                        "unexpected interrupted election at slot {index}: {status}"
                    );
                }
                if logical {
                    continue;
                }
                processes.push(json!([
                    status["application_pid"],
                    status["runtime_root"],
                    status["replica_id"],
                    status["replica_instance"],
                    status["replica_role"],
                    status["replication_endpoint"],
                    status["get_lsn_submissions"],
                    status["activate_submissions"],
                    status["add_replica_submissions"],
                    status["failover_progress"]
                ]));
                continue;
            }
            if scenario == Scenario::ActiveCopyFmRestart {
                ensure!(
                    status["replica_epoch"]["configuration"] == 0x1_0000_0003_i64
                        && status["replica_role"] == [2, 4, 3][index]
                        && status["fm_instance"] == 1
                        && status["generations"]["send"] == 1
                        && status["generations"]["receive"] == 1
                        && status["generations"]["pending_uploads"] == 0
                        && status["add_replica_submissions"].is_u64()
                        && status["host_replacement_count"] == 0,
                    "active copy changed local membership: {status}"
                );
                processes.push(status["add_replica_submissions"].clone());
            }
            if matches!(
                scenario,
                Scenario::PendingPromotionFmRestart
                    | Scenario::PromotedActivationFmRestart
                    | Scenario::LostConfigurationReply(
                        ConfigurationCut::Promotion | ConfigurationCut::PromotedAdmission
                    )
            ) {
                if index == 0 {
                    ensure!(
                        status["primary_swap_stage"]
                            == if held == Some(ConfigurationCut::Promotion) {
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
                } else if index == 2 {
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
                        && status["get_lsn_submissions"].is_u64()
                        && (logical || status["add_replica_submissions"].is_u64()),
                    "unexpected native activation: {status}"
                );
                processes.push(status["get_lsn_submissions"].clone());
                processes.push(
                    status[if logical {
                        "build_callbacks"
                    } else {
                        "add_replica_submissions"
                    }]
                    .clone(),
                );
                // The Node's native retry timer may resend Activate. Count
                // accepted FM replays separately from peer deliveries.
                ensure!(
                    status[if logical {
                        "logical_replays"
                    } else {
                        "activation_replays"
                    }] == u64::from(index == primary && generation == 2),
                    "unexpected FM activation replay: {status}"
                );
                if index == fresh {
                    ensure!(
                        status["last_activate_generation"] == if logical { 1 } else { generation },
                        "replacement did not receive the current generation's Activate: {status}"
                    );
                    if logical && generation == 2 {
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
            if scenario != Scenario::ActiveCopyFmRestart || generation == 1 {
                ensure!(
                    status["fm_instance"] == generation
                        && status["generations"]["send"] == generation
                        && status["generations"]["receive"] == generation
                        && status["generations"]["pending_uploads"] == 0
                        && status["host_replacement_count"] == 0
                        && status["control_unknown"] == false
                        && status["peers_connected"]
                            == if missing.is_some() && generation == 1 {
                                1
                            } else {
                                2
                            }
                        && status["fm_connected"] == true,
                    "incomplete FM fence: {status}"
                );
            }
            if let Some(cut) = scenario.lost_configuration() {
                let primary = index == cut.primary();
                ensure!(
                    status[if logical {
                        "logical_replays"
                    } else {
                        "configuration_replays"
                    }] == u64::from(primary && generation == 2)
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
                            && status["activation_replays"] == 0
                            && status["activate_submissions"].is_u64()
                            && (logical || status["add_replica_submissions"].is_u64()),
                        "admission replay did not retain all three members: {status}"
                    );
                    processes.push(status["activate_submissions"].clone());
                    processes.push(
                        status[if logical {
                            "build_callbacks"
                        } else {
                            "add_replica_submissions"
                        }]
                        .clone(),
                    );
                }
            }
            if build {
                let primary = usize::from(scenario.secondary_first());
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
                // Compare both snapshots after accounting for exactly one
                // successor AddReplica and one written reply on the Primary.
                let replay = i64::from(index == primary && generation == 2);
                if logical {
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
                    ensure!(
                        index != primary
                            || builds == if scenario.secondary_first() { 3 } else { 1 },
                        "missing original builds or repeated copy: {status}"
                    );
                    processes.push(builds.into());
                }
                for key in ["add_replica_submissions", "build_reply_writes"] {
                    if logical && key == "add_replica_submissions" {
                        continue;
                    }
                    let count = status[key]
                        .as_i64()
                        .context("missing build traffic count")?;
                    ensure!(count >= replay, "missing build replay: {status}");
                    processes.push((count - replay).into());
                }
            } else if let Some(slot) = missing {
                if scenario == Scenario::PendingPromotionFmRestart {
                    ensure!(
                        status["get_lsn_submissions"].is_u64(),
                        "missing election count"
                    );
                    processes.push(status["get_lsn_submissions"].clone());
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
                                == if index == 0 && held == Some(ConfigurationCut::Promotion) {
                                    "End"
                                } else {
                                    "Complete"
                                }
                                && status["failover_progress"].is_object(),
                            "operator fault preceded native failover completion: {status}"
                        );
                    }
                    0x2_0000_0003_i64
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
            (scenario != Scenario::PrimaryAppFailover && !scenario.disposable_pairs())
                || (scenario.secondary_first() && event["cycle"] == 0)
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
        if matches!(
            scenario,
            Scenario::RetryIdle {
                cut: IdleCut::Copy,
                ..
            }
        ) && event["cycle"] == 0
        {
            self.copy_barrier(namespace, &cohort, 1 - index, true, false)?;
        } else if scenario == Scenario::CopyHeldSecondaryRepair && event["cycle"] == 0 {
            self.copy_barrier(namespace, &cohort, index, true, false)?;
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
        } else if scenario == Scenario::LateRemovalFmRestart && event["cycle"] == 0 {
            self.repair_barrier(namespace, &cohort, 1, true, false, Barrier::Removal)?;
        } else if let Some(barrier) = scenario.promotion_barrier().filter(|_| event["cycle"] == 0) {
            self.repair_barrier(
                namespace,
                &cohort,
                barrier.promotion_slot(),
                true,
                false,
                barrier,
            )?;
        } else if matches!(
            scenario,
            Scenario::ActiveCopyFmRestart
                | Scenario::LostBuildReplyFmRestart
                | Scenario::ReplacementLoss
        ) && event["cycle"] == 0
        {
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
        let host_fault = scenario.disposable_pairs() && event["cycle"] == 1;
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

    fn retained_pair(
        &self,
        namespace: &str,
        cohort: &kuberic_operator::FrozenCohort,
        slot: usize,
    ) -> Result<k8s_openapi::api::core::v1::Pod> {
        let node = &cohort.allocation.nodes[slot];
        let binding = &cohort.bindings[slot];
        let failed: k8s_openapi::api::core::v1::Pod = serde_json::from_str(&self.kubectl(&[
            "-n",
            namespace,
            "get",
            "pod",
            &node.pod_name,
            "-o",
            "json",
        ])?)?;
        // Replacement ConfigMaps are versioned even though the Pod name is reused.
        let name = failed
            .spec
            .as_ref()
            .and_then(|s| s.volumes.as_ref())
            .and_then(|volumes| volumes.iter().find_map(|v| v.config_map.as_ref()))
            .context("missing mounted Node ConfigMap")?;
        let map: k8s_openapi::api::core::v1::ConfigMap =
            serde_json::from_str(&self.kubectl(&[
                "-n",
                namespace,
                "get",
                "configmap",
                &name.name,
                "-o",
                "json",
            ])?)?;
        ensure!(
            map.uid().as_ref() == Some(&binding.config_map_uid)
                && map.metadata.deletion_timestamp.is_none()
                && failed.uid().as_ref() == Some(&binding.pod_uid)
                && failed.metadata.deletion_timestamp.is_none()
                && failed
                    .finalizers()
                    .iter()
                    .any(|f| f == kuberic_operator::processes::FINALIZER)
                && failed
                    .status
                    .as_ref()
                    .is_some_and(|s| s.phase.as_deref() == Some("Failed")),
            "failed Pod or ConfigMap was released before removal proof"
        );
        Ok(failed)
    }

    fn original_pod(
        &self,
        namespace: &str,
        cohort: &kuberic_operator::FrozenCohort,
        index: usize,
    ) -> Result<()> {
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
        Ok(())
    }

    fn finish_without_fm(
        &self,
        namespace: &str,
        cohort: &kuberic_operator::FrozenCohort,
        pid: &str,
        scenario: Scenario,
    ) -> Result<Vec<Value>> {
        let status = self.kubectl(&[
            "-n",
            namespace,
            "exec",
            "deployment/kuberic-operator",
            "--",
            "cat",
            &format!("/proc/{pid}/status"),
        ])?;
        ensure!(
            status
                .lines()
                .any(|line| line.starts_with("State:") && line.contains("T (stopped)")),
            "original operator did not stop before callback release"
        );
        let cut = scenario.lost_configuration();
        let (primary, gate, counter) = match cut {
            Some(cut) => (
                cut.primary(),
                Barrier::ConfigurationReplay(cut),
                "configuration_reply_writes",
            ),
            None => (1, Barrier::BuildReplay, "build_reply_writes"),
        };
        let barrier =
            |hold, release| self.repair_barrier(namespace, cohort, primary, hold, release, gate);
        let held = barrier(false, false)?;
        if cut.is_none() {
            check_copy_build(cohort, &held, CopyStage::Held)?;
        }
        let writes = held["status"][counter]
            .as_u64()
            .context("missing original reply count")?;
        barrier(false, true)?;
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            let report = barrier(false, false)?;
            let status = &report["status"];
            // Retries accepted before the pause can produce several configuration
            // replies. Require a new write and a full drain, not a single receipt.
            if status[counter].as_u64().is_some_and(|n| n > writes)
                && status["fm_quiescent"] == true
            {
                if let Some(cut) = cut {
                    let (stage, queue) = if cut == ConfigurationCut::Promotion {
                        ("primary_swap_stage", "queued_failover_replies")
                    } else {
                        ("local_configuration_stage", "queued_configuration_replies")
                    };
                    ensure!(
                        held["held"] == true
                            && held["status"][stage] == "End"
                            && status[stage] == "Complete"
                            && status[queue] == 0
                            && status["replica_epoch"] == held["status"]["replica_epoch"]
                            && status["fm_connected"] == true
                            && status["fm_instance"] == 1,
                        "original configuration did not complete on the stopped FM link: {report}"
                    );
                } else {
                    check_copy_build(cohort, &report, CopyStage::Written)?;
                    ensure!(
                        status[counter] == writes + 1
                            && status["add_replica_submissions"]
                                == held["status"]["add_replica_submissions"]
                            && barrier(true, false)?["armed"] == true,
                        "build retried before FM takeover or copy guard was not armed"
                    );
                }
                return self.pair_processes(namespace, cohort, 1, scenario);
            }
            ensure!(
                Instant::now() < until,
                "original reply was not written while the FM was stopped: {report}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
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
            Barrier::BuildReplay => arguments.push("--build-replay"),
            Barrier::NegotiatingCopy => arguments.extend(["--build-replay", "--during-copy"]),
            Barrier::ConfigurationReplay(cut) => {
                arguments.extend(["--configuration-replay", cut.argument()])
            }
            Barrier::Activation => arguments.push("--activation"),
            Barrier::Promotion => arguments.push("--promotion"),
            Barrier::Catchup(cut) => arguments.extend(["--catchup", cut.argument()]),
            Barrier::PeerReply(cut) => arguments.extend(["--peer-reply", cut.argument()]),
            Barrier::CurrentConfiguration => arguments.push("--current-configuration"),
            Barrier::Admission => arguments.push("--admission"),
            Barrier::Removal => arguments.push("--removal"),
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

    fn release_held_copy(&self, namespace: &str, event: &Value, fault: &Value) -> Result<bool> {
        ensure!(
            event["cohort"] == fault["cohort"],
            "copy hold changed original cohort"
        );
        let cohort: kuberic_operator::FrozenCohort =
            serde_json::from_value(event["cohort"].clone())?;
        let victim = usize::try_from(event["victim"].as_u64().context("copy victim")?)?;
        let report = self.copy_barrier(namespace, &cohort, victim, false, false)?;
        if report["held"] != true {
            return Ok(false);
        }
        let set: kuberic_operator::KubericSet = serde_json::from_str(&self.kubectl(&[
            "-n",
            namespace,
            "get",
            "kubericset",
            &cohort.allocation.resource_name,
            "-o",
            "json",
        ])?)?;
        let status = set.status.as_ref().context("copy-held controller status")?;
        ensure!(
            set.uid().as_deref() == Some(&cohort.allocation.resource_uid)
                && status.cohort().as_ref() == Some(&cohort)
                && status.phase != kuberic_operator::ControllerPhase::Blocked,
            "copy hold changed accepted authority or blocked: {set:?}"
        );
        if status.phase != kuberic_operator::ControllerPhase::Restoring {
            return Ok(false);
        }
        let primary = cohort.fm_config()?.primary_index()?;
        let service: k8s_openapi::api::core::v1::Service =
            serde_json::from_str(&self.kubectl(&[
                "-n",
                namespace,
                "get",
                "service",
                &kuberic_operator::resources::write_service_name(&cohort.allocation.resource_name),
                "-o",
                "json",
            ])?)?;
        ensure!(
            status.primary_node_id.as_ref() == Some(&cohort.allocation.nodes[primary].node_id)
                && status.service_endpoint.as_deref() == fault["primary_endpoint"].as_str()
                && service
                    .spec
                    .as_ref()
                    .and_then(|spec| spec.selector.as_ref())
                    .and_then(|selector| selector.get(kuberic_operator::resources::POD_UID))
                    == Some(&cohort.bindings[primary].pod_uid),
            "copy-held repair changed admitted Primary routing"
        );
        let fresh = &report["status"];
        ensure!(
            fresh["replica_id"]
                .as_i64()
                .context("fresh copy identity")?
                > fault["report"]["replica_id"]
                    .as_i64()
                    .context("predecessor identity")?
                && fresh["replica_role"] == 2
                && fresh["local_configuration_complete"] == false,
            "copy-held fresh replica was admitted before native build: {report}"
        );
        eprintln!(
            "{}",
            json!({
                "event": "copy_held_nonvoting", "set_uid": cohort.allocation.resource_uid,
                "pod_uid": cohort.bindings[victim].pod_uid, "status": fresh,
            })
        );
        self.copy_barrier(namespace, &cohort, victim, false, true)?;
        Ok(true)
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
        if cohort.allocation.spec.disposable_pairs {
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
        } else {
            ensure!(
                event["cohort"] == fault["cohort"],
                "restoration changed original cohort"
            );
        }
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
                if cohort.allocation.spec.disposable_pairs {
                    let pair = &cohort.fm_config()?.nodes[index];
                    ensure!(
                        status["replica_id"] == pair.replica_id
                            && status["replica_instance"] == pair.replica_instance
                            && status["host_replacement_count"] == 0,
                        "unexpected replacement status: {status}"
                    );
                    continue;
                }
                ensure!(
                    status["replica_id"].as_i64().context("restored replica")?
                        > old["replica_id"].as_i64().context("predecessor replica")?
                        && status["replica_instance"]
                            .as_i64()
                            .context("restored instance")?
                            > old["replica_instance"]
                                .as_i64()
                                .context("predecessor instance")?
                        && status["application_pid"] != old["application_pid"]
                        && status["retired_applications"]
                            .as_array()
                            .context("retired original applications")?
                            .iter()
                            .any(|retired| retired["pid"] == old["application_pid"]
                                && retired["reaped"] == true
                                && retired["group_drained"] == true
                                && retired["root_removed"] == true
                                && retired["forced"].is_boolean()),
                    "fresh replica lacks positive original-host cleanup: {status}"
                );
            }
        }
        self.apply(&json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {
            "namespace": namespace, "name": format!("host-restored-{}", event["cycle"].as_u64().context("repair cycle")?)
        }, "data": {"setUid": cohort.allocation.resource_uid}}))?;
        Ok(true)
    }
}

#[derive(Clone, Copy)]
enum CopyStage {
    Held,
    Unsent,
    Written,
}

fn check_copy_build(
    cohort: &kuberic_operator::FrozenCohort,
    report: &Value,
    stage: CopyStage,
) -> Result<()> {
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
            && match stage {
                CopyStage::Held =>
                    report["held"] == true
                        && build["result"].is_null()
                        && build["queued_replies"] == 0,
                CopyStage::Unsent | CopyStage::Written => {
                    let written = matches!(stage, CopyStage::Written);
                    report["retired"] == "completed"
                        && build["result"] == 0
                        && build["queued_replies"] == u64::from(!written)
                        && primary["fm_connected"] == written
                        && primary["fm_quiescent"] == written
                }
            },
        "unexpected original-session build evidence: {report}"
    );
    Ok(())
}

fn scenario_resources(
    namespace: &str,
    cluster: &str,
    image: &str,
    scenario: Scenario,
    logical: bool,
) -> Result<Value> {
    let arguments = match scenario {
        Scenario::Bootstrap => vec!["run"],
        Scenario::NodeAuthority => vec!["run", "--node-authority"],
        Scenario::DeleteDuringBootstrap => vec!["run", "--early-delete"],
        Scenario::StaggeredShutdown => vec!["run", "--staggered-shutdown"],
        Scenario::PrimaryAppFailover => vec!["run", "--primary-app-failover"],
        Scenario::DisposablePairs => vec!["run", "--disposable-pairs"],
        Scenario::ReplacementLoss => vec!["run", "--disposable-pairs", "--replacement-loss"],
        Scenario::RetryIdle { cut, promoted } => {
            let mut args = vec!["run", "--disposable-pairs", "--retry-idle", cut.argument()];
            if promoted {
                args.push("--promoted-idle");
            }
            args
        }
        Scenario::HealthyFmRestart => vec!["run", "--disposable-pairs", "--healthy-fm-restart"],
        Scenario::RemovedSecondaryFmRestart => {
            vec!["run", "--disposable-pairs", "--after-secondary-removal"]
        }
        Scenario::PendingRemovalFmRestart => vec![
            "run",
            "--disposable-pairs",
            "--after-secondary-removal",
            "--pending-removal",
        ],
        Scenario::LateRemovalFmRestart => vec![
            "run",
            "--disposable-pairs",
            "--after-secondary-removal",
            "--pending-removal",
            "--late-removal",
        ],
        Scenario::PendingPromotionFmRestart => vec![
            "run",
            "--disposable-pairs",
            "--after-primary-removal",
            "--pending-promotion",
        ],
        Scenario::ActivePromotionFmRestart => vec![
            "run",
            "--disposable-pairs",
            "--after-primary-removal",
            "--pending-promotion",
            "--active-promotion",
        ],
        Scenario::CatchupFmRestart(cut) => vec![
            "run",
            "--disposable-pairs",
            "--after-primary-removal",
            "--pending-promotion",
            "--catchup",
            cut.argument(),
        ],
        Scenario::PeerPromotionFmRestart(cut) => vec![
            "run",
            "--disposable-pairs",
            "--after-primary-removal",
            "--pending-promotion",
            "--peer-reply",
            cut.argument(),
        ],
        Scenario::LatePromotionFmRestart => vec![
            "run",
            "--disposable-pairs",
            "--after-primary-removal",
            "--pending-promotion",
            "--late-promotion",
        ],
        Scenario::RemovedPrimaryFmRestart => {
            vec!["run", "--disposable-pairs", "--after-primary-removal"]
        }
        Scenario::AdmissionFmRestart => vec!["run", "--disposable-pairs", "--admission-restart"],
        Scenario::ActivationFmRestart => vec![
            "run",
            "--disposable-pairs",
            "--admission-restart",
            "--activation-restart",
        ],
        Scenario::PromotedActivationFmRestart => vec![
            "run",
            "--disposable-pairs",
            "--admission-restart",
            "--activation-restart",
            "--after-promotion",
        ],
        Scenario::LateAdmissionFmRestart | Scenario::PromotedLateAdmissionFmRestart => vec![
            "run",
            "--disposable-pairs",
            "--admission-restart",
            "--late-admission",
            if scenario == Scenario::LateAdmissionFmRestart {
                "original"
            } else {
                "promoted"
            },
        ],
        Scenario::BuildFmRestart => vec!["run", "--disposable-pairs", "--build-restart"],
        Scenario::LostConfigurationReply(cut) => vec![
            "run",
            "--disposable-pairs",
            "--lost-configuration-reply",
            cut.argument(),
        ],
        Scenario::LostBuildReplyFmRestart => vec![
            "run",
            "--disposable-pairs",
            "--build-restart",
            "--lost-build-reply",
        ],
        Scenario::ActiveCopyFmRestart => vec![
            "run",
            "--disposable-pairs",
            "--build-restart",
            "--active-copy",
        ],
        Scenario::RepairedFmRestart | Scenario::SecondaryRepairedFmRestart => vec![
            "run",
            "--disposable-pairs",
            "--healthy-fm-restart",
            "--after-repair",
            if scenario == Scenario::RepairedFmRestart {
                "primary"
            } else {
                "secondary"
            },
        ],
        Scenario::SecondaryAppRepair => vec!["run", "--secondary-app-repair"],
        Scenario::CopyHeldSecondaryRepair => vec!["run", "--secondary-app-repair", "--hold-copy"],
        Scenario::Switchover => vec!["run", "--switchover"],
    };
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
                        {"name": "KUBERIC_TEST_IMAGE", "value": image},
                        {"name": "KUBERIC_TEST_LOGICAL_FM", "value": logical.to_string()}
                    ]}]
            }
         }}}
    ]});
    if !scripted {
        let mut installation = kuberic_operator::deploy::installation(namespace, image)?;
        if scenario.disposable_pairs() {
            if scenario.removed_slot().is_some() && !scenario.pending_removal() {
                // Keep the failed Pod and its crash evidence until the original
                // operator is gone. No fault-injection hook in the operator.
                let role = installation["items"]
                    .as_array_mut()
                    .context("installation")?
                    .iter_mut()
                    .find(|item| item["kind"] == "Role")
                    .context("operator role")?;
                for rule in role["rules"].as_array_mut().context("operator rules")? {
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
            }
            let deployment = installation["items"]
                .as_array_mut()
                .context("installation")?
                .iter_mut()
                .find(|item| item["kind"] == "Deployment")
                .context("missing operator")?;
            if let Scenario::RetryIdle { cut, .. } = scenario {
                deployment["spec"]["template"]["spec"]["containers"][0]["env"]
                    .as_array_mut()
                    .context("operator environment")?
                    .push(json!({"name":"KUBERIC_TEST_IDLE_HOLD","value":cut.argument()}));
            }
            deployment["spec"]["template"]["spec"]["containers"][0]["args"] = if scenario
                .activation_slots()
                .is_some()
            {
                json!([
                    "run",
                    "--experimental-disposable-pairs",
                    "--experimental-healthy-fm-restart",
                    "--experimental-admission-restart",
                    if scenario == Scenario::PromotedActivationFmRestart {
                        "--experimental-promoted-activation-restart"
                    } else {
                        "--experimental-activation-restart"
                    }
                ])
            } else if scenario.holds_repair_commit()
                || scenario.replays_build()
                || scenario.lost_configuration().is_some()
                || scenario.active_interruption()
            {
                json!([
                    "run",
                    "--experimental-disposable-pairs",
                    "--experimental-healthy-fm-restart",
                    match scenario {
                        Scenario::LostConfigurationReply(cut) => match cut {
                            ConfigurationCut::Removal => "--experimental-pending-removal-restart",
                            ConfigurationCut::Promotion =>
                                "--experimental-pending-promotion-restart",
                            ConfigurationCut::Admission | ConfigurationCut::PromotedAdmission =>
                                "--experimental-admission-restart",
                        },
                        Scenario::PendingRemovalFmRestart | Scenario::LateRemovalFmRestart =>
                            "--experimental-pending-removal-restart",
                        Scenario::PendingPromotionFmRestart
                        | Scenario::CatchupFmRestart(_)
                        | Scenario::PeerPromotionFmRestart(_)
                        | Scenario::LatePromotionFmRestart
                        | Scenario::ActivePromotionFmRestart =>
                            "--experimental-pending-promotion-restart",
                        Scenario::AdmissionFmRestart
                        | Scenario::LateAdmissionFmRestart
                        | Scenario::PromotedLateAdmissionFmRestart =>
                            "--experimental-admission-restart",
                        _ => "--experimental-build-restart",
                    }
                ])
            } else if scenario.removed_slot().is_some() {
                json!([
                    "run",
                    "--experimental-disposable-pairs",
                    "--experimental-healthy-fm-restart",
                    if scenario == Scenario::RemovedPrimaryFmRestart {
                        "--experimental-removed-primary-restart"
                    } else {
                        "--experimental-removed-secondary-restart"
                    }
                ])
            } else if scenario.restarts_fm() {
                json!([
                    "run",
                    "--experimental-disposable-pairs",
                    "--experimental-healthy-fm-restart"
                ])
            } else {
                json!(["run", "--experimental-disposable-pairs"])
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
    let gated = context.path().join("gated-package/LocalService/Code");
    fs::create_dir_all(gated.join("native"))?;
    fs::copy(
        artifacts
            .get("hosting-local-app")
            .context("missing gated sample application")?,
        gated.join("native/hosting-local-app"),
    )?;
    fs::write(
        gated.join("hosting-local-app"),
        include_bytes!("../../kuberic-tests/src/process/gated-app.sh"),
    )?;
    fs::set_permissions(
        gated.join("hosting-local-app"),
        fs::Permissions::from_mode(0o755),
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
        fs::copy(
            root()
                .join("fube/crates/samples/hosting-local-app/pkg-stateful")
                .join(relative),
            context.path().join("gated-package").join(relative),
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
