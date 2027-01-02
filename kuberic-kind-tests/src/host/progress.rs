use std::net::SocketAddrV4;

use kuberic_operator::FrozenCohort;

use super::*;

impl Cluster {
    // Install the fault in the disposable Primary's own network namespace.
    // Its deletion removes the rule; neither survivor's traffic is filtered.
    pub(super) fn hold_replication(&self, namespace: &str, cohort: &FrozenCohort) -> Result<()> {
        let source = self.original_pod(namespace, cohort, 1)?;
        let target = self.inspect_survivor(namespace, cohort, 0)?;
        let address: SocketAddrV4 = target["replication_endpoint"]
            .as_str()
            .and_then(|endpoint| endpoint.split_once('/'))
            .context("missing Secondary replication endpoint")?
            .0
            .parse()?;
        let fm = cohort.fm_config()?;
        let spec = source.spec.context("Primary Pod spec")?;
        let worker = spec.node_name.context("Primary worker")?;
        ensure!(
            spec.host_network != Some(true)
                && fm.primary_index()? == 1
                && address.ip().to_string() == cohort.bindings[0].ip
                && target["replica_role"] == 3
                && address.port() != fm.nodes[0].address.port()
                && String::from_utf8(
                    checked(Command::new("kind").args(["get", "nodes", "--name", &self.name]))?
                        .stdout
                )?
                .lines()
                .any(|node| node == worker),
            "replication fault requires the original isolated Primary and Secondary"
        );
        let runtime = |args: &[&str]| -> Result<Value> {
            let output = checked(
                Command::new("docker")
                    .args(["exec", &worker, "crictl"])
                    .args(args),
            )?;
            Ok(serde_json::from_slice(&output.stdout)?)
        };
        let pods = runtime(&["pods", "-o", "json", "--namespace", namespace])?;
        let sandbox = pods["items"]
            .as_array()
            .context("sandbox list")?
            .iter()
            .find(|p| {
                p["metadata"]["uid"] == cohort.bindings[1].pod_uid && p["state"] == "SANDBOX_READY"
            })
            .and_then(|p| p["id"].as_str())
            .context("missing original Primary sandbox")?;
        let details = runtime(&["inspectp", sandbox])?;
        ensure!(
            details["status"]["metadata"]["uid"] == cohort.bindings[1].pod_uid
                && details["status"]["network"]["ip"] == cohort.bindings[1].ip,
            "Primary sandbox identity changed"
        );
        let net = details["info"]["runtimeSpec"]["linux"]["namespaces"]
            .as_array()
            .context("sandbox namespaces")?
            .iter()
            .find(|n| n["type"] == "network")
            .and_then(|n| n["path"].as_str())
            .filter(|path| {
                let path = Path::new(path);
                matches!(
                    path.parent().and_then(Path::to_str),
                    Some("/var/run/netns" | "/run/netns")
                ) && path
                    .file_name()
                    .is_some_and(|name| name.as_encoded_bytes().starts_with(b"cni-"))
            })
            .context("expected a private CNI network namespace")?;
        checked(Command::new("docker").args([
            "exec",
            &worker,
            "nsenter",
            &format!("--net={net}"),
            "iptables",
            "-I",
            "OUTPUT",
            "-p",
            "tcp",
            "-s",
            &cohort.bindings[1].ip,
            "-d",
            &cohort.bindings[0].ip,
            "--dport",
            &address.port().to_string(),
            "-j",
            "DROP",
        ]))?;
        Ok(())
    }

    pub(super) fn verify_redirect(
        &self,
        namespace: &str,
        event: &Value,
        scenario: Scenario,
    ) -> Result<()> {
        let cohort: FrozenCohort = serde_json::from_value(event["cohort"].clone())?;
        ensure!(
            event["set_uid"] == cohort.allocation.resource_uid,
            "foreign redirect"
        );
        let until = Instant::now() + Duration::from_secs(5);
        let first = loop {
            let status = self.inspect_survivor(namespace, &cohort, 0)?;
            if status["primary_swap_stage"] == "ChangeConfiguration" {
                break status;
            }
            ensure!(
                Instant::now() < until,
                "missing ChangeConfiguration: {status}"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        let selected = self.inspect_survivor(namespace, &cohort, 2)?;
        let progress = &first["failover_progress"];
        let target = &cohort.bindings[2].pair.replica;
        let change = &first["redirect_recommendation"];
        ensure!(
            first["replica_role"] == 3
                && first["primary_callbacks"] == 0
                && first["service_endpoint"] == ""
                && first["replica_epoch"]["configuration"] == 0x2_0000_0003_i64
                && progress["local"] == 0
                && progress["remote"] == json!([1])
                && change
                    == &json!([{"replica_id": target.replica_id, "replica_instance": target.replica_instance,
                    "first_lsn": 1, "last_lsn": 1}])
                && selected["replica_role"] == 3
                && selected["primary_callbacks"] == 0
                && selected["primary_swap_stage"].is_null()
                && selected["get_lsn_submissions"]
                    .as_u64()
                    .is_some_and(|n| n > 0),
            "expected a responsive lagging candidate before redirect dispatch: {first}; {selected}"
        );
        eprintln!("native pre-dispatch GetLSN: {progress}, recommendation: {change}");
        if scenario == Scenario::UndispatchedRedirectFmRestart {
            return Ok(());
        }
        self.kubectl(&[
            "-n",
            namespace,
            "exec",
            "deployment/kuberic-operator",
            "--",
            "touch",
            "/tmp/kuberic-redirect.release",
        ])?;
        Ok(())
    }
}
